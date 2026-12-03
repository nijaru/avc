use super::*;

/// The explicitly authenticated endpoint for one service, not a public URL or Git remote.
#[derive(Clone)]
pub struct TlsPeer {
    address: http::uri::Authority,
    server: ServerName<'static>,
    tls: Arc<ClientConfig>,
    store: Option<String>,
    format: Format,
}

enum Upload {
    Archive(Option<RefValue>),
    Delta(RefValue),
}

#[derive(Clone, Copy)]
enum Have {
    None,
    Offer(Id),
    RequireDelta { base: Id, tip: RefValue },
}

impl Have {
    fn revision(self) -> Option<Id> {
        match self {
            Self::None => None,
            Self::Offer(id) | Self::RequireDelta { base: id, .. } => Some(id),
        }
    }
}

impl TlsPeer {
    pub fn new(endpoint: &str, tls_config: &Path) -> Result<Self> {
        let authority = endpoint
            .strip_prefix("avc+https://")
            .filter(|authority| !authority.contains(['/', '?', '#', '@']))
            .ok_or_else(|| invalid("expected avc+https://HOST:PORT"))?;
        let address: http::uri::Authority = authority
            .parse()
            .map_err(|_| invalid("invalid native TLS authority"))?;
        if address.port_u16().is_none_or(|port| port == 0) {
            return Err(invalid("native TLS endpoint requires an explicit port"));
        }
        let host = address.host();
        let host = host
            .strip_prefix('[')
            .and_then(|h| h.strip_suffix(']'))
            .unwrap_or(host);
        let server = ServerName::try_from(host.to_owned())
            .map_err(|_| invalid("invalid native TLS server name"))?;
        let (base, settings): (_, ClientIdentity) = config(tls_config)?;
        let format = archive_format(settings.large_blob_history)?;
        let identity = Identity {
            ca: settings.ca,
            certificate: settings.certificate,
            key: settings.key,
        };
        let tls = Arc::new(identity.client(&base)?);
        Ok(Self {
            address,
            server,
            tls,
            store: None,
            format,
        })
    }

    /// Fail closed if a compatible hostname starts serving another repository.
    pub fn bind_store(mut self, store: &str) -> Result<Self> {
        check_store(store)?;
        self.store = Some(store.into());
        Ok(self)
    }

    fn require_store(&self, actual: &str) -> Result<()> {
        check_store(actual)?;
        if self.store.as_deref().is_some_and(|store| store != actual) {
            return Err(invalid("native peer store does not match the bound store"));
        }
        Ok(())
    }

    /// Verify and materialize a pinned named tip before no-clobber publication.
    pub fn clone_history(
        &self,
        name: &RefName,
        revision: Option<Id>,
        dest: &Path,
    ) -> Result<Selection> {
        let project = fresh_project::FreshProject::new(dest)?;
        let (pin, file) = self.download(name, revision)?;
        clone_pinned(project, name, pin, file, self.format)
    }

    /// Clone through a named checkpoint and a strict delta from the same
    /// authenticated store. Only the verified target becomes visible.
    pub fn clone_history_from_checkpoint(
        &self,
        name: &RefName,
        revision: Option<Id>,
        checkpoint_name: &RefName,
        checkpoint_revision: Option<Id>,
        dest: &Path,
    ) -> Result<Selection> {
        if name == checkpoint_name {
            return Err(invalid("clone checkpoint must name a separate reference"));
        }
        let project = fresh_project::FreshProject::new(dest)?;
        let (store, checkpoint) = self.observe(checkpoint_name)?;
        let checkpoint = checkpoint.ok_or_else(|| invalid("no such clone checkpoint"))?;
        if checkpoint_revision.is_some_and(|id| id != checkpoint.revision) {
            return Err(invalid(
                "clone checkpoint does not match the required revision",
            ));
        }
        let peer = self.clone().bind_store(&store)?;
        let (_, pin) = peer.observe_clone_tip(name, revision, Some(checkpoint.revision))?;
        let (base_pin, archive) = peer.download(checkpoint_name, Some(checkpoint.revision))?;
        if base_pin != checkpoint {
            return Err(invalid("clone checkpoint changed after observation"));
        }
        peer.finish_checkpoint_clone(project, name, pin, Some(checkpoint.revision), archive)
    }

    /// Clone using an exact owning ancestor of the target, without publishing
    /// a separate checkpoint reference on the serving store.
    pub fn clone_history_from_ancestor(
        &self,
        name: &RefName,
        revision: Option<Id>,
        ancestor: Id,
        dest: &Path,
    ) -> Result<Selection> {
        if ancestor.kind != crate::REVISION_KIND {
            return Err(invalid("clone checkpoint must be a revision ID"));
        }
        self.clone_history_with_ancestor(name, revision, Some(ancestor), dest)
    }

    /// Ask the server to fit the history into a full archive or a checkpoint
    /// archive followed by one delta. Never changes the target or its profile.
    pub fn clone_history_auto_checkpoint(
        &self,
        name: &RefName,
        revision: Option<Id>,
        dest: &Path,
    ) -> Result<Selection> {
        self.clone_history_with_ancestor(name, revision, None, dest)
    }

    fn clone_history_with_ancestor(
        &self,
        name: &RefName,
        revision: Option<Id>,
        ancestor: Option<Id>,
        dest: &Path,
    ) -> Result<Selection> {
        let project = fresh_project::FreshProject::new(dest)?;
        let (store, pin) = self.observe_clone_tip(name, revision, ancestor)?;
        let peer = self.clone().bind_store(&store)?;
        let archive = peer.download_ancestor(name, pin, ancestor)?;
        peer.finish_checkpoint_clone(project, name, pin, ancestor, archive)
    }

    fn observe_clone_tip(
        &self,
        name: &RefName,
        revision: Option<Id>,
        base: Option<Id>,
    ) -> Result<(String, RefValue)> {
        let (store, pin) = self.observe(name)?;
        let pin = pin.ok_or_else(|| invalid("no such native reference on the peer"))?;
        if revision.is_some_and(|id| id != pin.revision) || Some(pin.revision) == base {
            return Err(invalid(
                "clone requires a pinned tip distinct from the checkpoint",
            ));
        }
        Ok((store, pin))
    }

    fn download_ancestor(
        &self,
        name: &RefName,
        pin: RefValue,
        ancestor: Option<Id>,
    ) -> Result<File> {
        let body = encode(&AncestorQuery {
            name: name.as_str().into(),
            tip: pin.into(),
            ancestor: ancestor.map(|id| id.to_string()),
        })?;
        let (route, expected_type) = if self.format == Format::LargeHistory {
            (LARGE_ANCESTOR, LARGE_HISTORY)
        } else {
            (ANCESTOR, HISTORY)
        };
        runtime()?.block_on(async {
            timeout(SESSION, async {
                let response = self.exchange(route, body, None, None).await?;
                match response.status() {
                    StatusCode::NOT_FOUND => {
                        return Err(invalid(
                            "peer does not serve clone ancestors in this history profile",
                        ));
                    }
                    StatusCode::UNPROCESSABLE_ENTITY => {
                        return Err(invalid(
                            "clone checkpoint is not an owning ancestor of the pinned tip",
                        ));
                    }
                    StatusCode::PAYLOAD_TOO_LARGE if ancestor.is_none() => {
                        return Err(invalid(
                            "no first-parent checkpoint fits the native TLS transfer bound",
                        ));
                    }
                    _ => check_response(&response, "clone target changed after observation")?,
                }
                let (parts, stream) = response.into_parts();
                if history_pin(&parts.headers, self.store.as_deref())? != pin
                    || header_str(&parts.headers, "content-type")? != expected_type
                {
                    return Err(invalid(
                        "wrong store, tip or history profile for clone ancestor",
                    ));
                }
                let length = content_length(&parts.headers, MAX_HISTORY)?;
                receive_file(stream, length).await
            })
            .await?
        })
    }

    fn finish_checkpoint_clone(
        &self,
        project: fresh_project::FreshProject,
        name: &RefName,
        pin: RefValue,
        requested: Option<Id>,
        archive: File,
    ) -> Result<Selection> {
        let (header, base) = history_stream::Import::read_staged(archive, self.format)?;
        let checkpoint = requested
            .or(header.revision)
            .ok_or_else(|| invalid("clone checkpoint has no authored revision"))?;
        base.require_pin(&header, checkpoint)?;
        if requested.is_none() && checkpoint == pin.revision {
            return clone_prepared(project, name, pin, (header, base));
        }
        let branch = name.as_str().parse()?;
        let target = self.download_history(
            name,
            Some(pin.revision),
            Have::RequireDelta {
                base: checkpoint,
                tip: pin,
            },
        )?;
        let HistoryBody::Delta(file, offered, format) = target.body else {
            return Err(invalid(
                "peer did not supply a delta from the exact clone checkpoint",
            ));
        };
        let delta = history_stream::delta::Delta::read(file, offered, pin.revision, format)?;
        project.publish(".avc-clone-", |repo| {
            let checkpoint = base.publish(repo, header, "clone-checkpoint", None)?.after;
            let selected = delta.select_in_clone(repo, checkpoint)?;
            Ok(repo
                .change_branch(
                    BranchAction::New,
                    &branch,
                    selected.generation,
                    "clone-branch",
                )?
                .after)
        })
    }

    /// Download a complete pinned history for admission into an independent store.
    pub fn download_for_fetch(&self, name: &RefName, revision: Option<Id>) -> Result<PullHistory> {
        self.download_history(name, revision, Have::None)
    }

    pub fn download(&self, name: &RefName, revision: Option<Id>) -> Result<(RefValue, File)> {
        let history = self.download_history(name, revision, Have::None)?;
        match history.body {
            HistoryBody::Archive(file, _) => Ok((history.pin, file)),
            _ => Err(invalid("unsolicited conditional history response")),
        }
    }

    /// Offer an exact locally held revision, not proof that its bytes are intact.
    pub fn download_for_pull(&self, name: &RefName, have: Id) -> Result<PullHistory> {
        self.download_history(name, None, Have::Offer(have))
    }

    fn download_history(
        &self,
        name: &RefName,
        revision: Option<Id>,
        have: Have,
    ) -> Result<PullHistory> {
        let query = HistoryQuery {
            name: name.as_str().into(),
            revision: revision.map(|id| id.to_string()),
        };
        let body = encode(&query)?;
        let route = if self.format == Format::LargeHistory {
            LARGE_ROUTE
        } else {
            ROUTE
        };
        runtime()?.block_on(async {
            timeout(SESSION, async {
                let response = self.exchange(route, body, None, have.revision()).await?;
                read_history(
                    response,
                    name,
                    revision,
                    have,
                    self.store.as_deref(),
                    self.format,
                )
                .await
            })
            .await?
        })
    }

    pub fn observe(&self, name: &RefName) -> Result<(String, Option<RefValue>)> {
        let (store, tip, _) = self.observe_for_push(name)?;
        Ok((store, tip))
    }

    /// Observe an exact lease and whether this holder accepts delta uploads.
    pub fn observe_for_push(&self, name: &RefName) -> Result<(String, Option<RefValue>, bool)> {
        let body = encode(&HistoryQuery {
            name: name.as_str().into(),
            revision: None,
        })?;
        runtime()?.block_on(async {
            timeout(SESSION, async {
                let response = self.exchange(REF, body, None, None).await?;
                let delta = response
                    .headers()
                    .get(PUBLISH_DELTA)
                    .is_some_and(|v| v == "1");
                let supports_large = response
                    .headers()
                    .get(PUBLISH_LARGE_HISTORY)
                    .is_some_and(|v| v == "1");
                let large_delta = response
                    .headers()
                    .get(PUBLISH_LARGE_DELTA)
                    .is_some_and(|v| v == "1");
                let answer: RefReply = read_json_response(response).await?;
                self.require_store(&answer.store)?;
                if self.format == Format::LargeHistory && !supports_large {
                    return Err(invalid("native peer does not enable large-blob history"));
                }
                Ok((
                    answer.store,
                    answer.tip.map(TryInto::try_into).transpose()?,
                    if self.format == Format::LargeHistory {
                        large_delta
                    } else {
                        delta
                    },
                ))
            })
            .await?
        })
    }

    /// List a byte-ordered metadata page, without fetching objects.
    pub fn references(&self, after: Option<&RefName>, limit: usize) -> Result<NativeRefPage> {
        check_page_limit(limit)?;
        let query = RefListQuery {
            store: self.store.clone(),
            after: after.map(|cursor| cursor.as_str().into()),
            limit,
        };
        let body = encode(&query)?;
        let answer: RefListReply = runtime()?.block_on(async {
            timeout(SESSION, async {
                let response = self.exchange(REFS, body, None, None).await?;
                if response.status() == StatusCode::NOT_FOUND {
                    return Err(invalid("native peer does not support reference listing"));
                }
                read_json_response(response).await
            })
            .await?
        })?;
        self.require_store(&answer.store)?;
        if answer.refs.len() > limit || (answer.more && answer.refs.is_empty()) {
            return Err(invalid("invalid native peer reference page length"));
        }
        let mut refs: Vec<NamedRef> = Vec::with_capacity(answer.refs.len());
        for entry in answer.refs {
            let name: RefName = entry.name.parse()?;
            if refs
                .last()
                .map(|entry| &entry.name)
                .or(after)
                .is_some_and(|prev| prev >= &name)
            {
                return Err(invalid(
                    "native peer reference page is not strictly ordered after the cursor",
                ));
            }
            refs.push(NamedRef {
                name,
                value: entry.tip.try_into()?,
            });
        }
        Ok(NativeRefPage {
            store: answer.store,
            refs,
            more: answer.more,
        })
    }

    /// Observe an exact live or retired lease with a ref-maintainer grant.
    pub fn reference_state(&self, name: &RefName) -> Result<(String, RefState)> {
        let query = RefStateQuery {
            store: self.store.clone(),
            name: name.as_str().into(),
        };
        let reply: RefStateReply = self.lifecycle_control(REF_STATE, &query)?;
        self.require_store(&reply.store)?;
        if reply.name != name.as_str() {
            return Err(invalid("peer returned a different reference name"));
        }
        Ok((reply.store, reply.state.try_into()?))
    }

    /// Retire an exact live reference on a bound store. Retry with the same key and lease.
    pub fn retire_reference(
        &self,
        name: &RefName,
        expected: RefValue,
        key: &str,
    ) -> Result<RefReceipt> {
        self.change_reference(LifecycleAction::Retire, name, expected, key)
    }

    /// Reopen an exact retired reference on a bound store, without moving its revision.
    pub fn reopen_reference(
        &self,
        name: &RefName,
        expected: RefValue,
        key: &str,
    ) -> Result<RefReceipt> {
        self.change_reference(LifecycleAction::Reopen, name, expected, key)
    }

    fn change_reference(
        &self,
        action: LifecycleAction,
        name: &RefName,
        expected: RefValue,
        key: &str,
    ) -> Result<RefReceipt> {
        let store = self
            .store
            .as_ref()
            .ok_or_else(|| invalid("remote reference changes require an exact store pin"))?;
        check_request_key(key)?;
        check_lease(expected)?;
        let next = expected
            .generation
            .checked_add(1)
            .filter(|n| *n <= i64::MAX as u64)
            .ok_or(Error::Limit("reference generation exhausted"))?;
        let reply: RefStateReply = self.lifecycle_control(
            REF_LIFECYCLE,
            &LifecycleQuery {
                store: store.clone(),
                name: name.as_str().into(),
                action,
                expected: expected.into(),
                key: key.into(),
            },
        )?;
        self.require_store(&reply.store)?;
        let after = RefValue {
            generation: next,
            revision: expected.revision,
        };
        if reply.name != name.as_str() || RefState::try_from(reply.state)? != action.state(after) {
            return Err(invalid(
                "native peer lifecycle receipt disagrees with the requested transition",
            ));
        }
        Ok(RefReceipt {
            request_key: key.into(),
            name: name.clone(),
            before: Some(expected),
            after,
            operation: action.operation(after.revision),
        })
    }

    fn lifecycle_control(&self, route: &str, query: &impl Serialize) -> Result<RefStateReply> {
        let body = encode(query)?;
        runtime()?.block_on(async {
            timeout(SESSION, async {
                let response = self.exchange(route, body, None, None).await?;
                match response.status() {
                    StatusCode::UNPROCESSABLE_ENTITY => return Err(invalid("native peer refused the reference transition: check the exact lease, reference class, and retained history")),
                    StatusCode::SERVICE_UNAVAILABLE => return Err(invalid("native peer could not confirm durable storage; retry the exact reference request")),
                    StatusCode::NOT_FOUND => return Err(invalid("native peer does not support ref maintenance")),
                    StatusCode::INTERNAL_SERVER_ERROR => return Err(invalid("native peer could not confirm the reference request; retry with the exact same inputs")),
                    _ => {}
                }
                check_response(&response, "native ref lifecycle request key was reused with different input")?;
                let (parts, stream) = response.into_parts();
                read_json(&parts.headers, stream).await
            })
            .await?
        })
    }

    pub fn publication(&self, store: &str, key: &str) -> Result<NativePublication> {
        self.require_store(store)?;
        check_request_key(key)?;
        let result: ResultWire = self.control(
            STATUS,
            &StatusQuery {
                store: store.into(),
                key: key.into(),
            },
        )?;
        result.decode(key)
    }

    pub fn push_history(
        &self,
        project: &Path,
        store: &str,
        name: &RefName,
        revision: Id,
        expected: Option<RefValue>,
        key: &str,
    ) -> Result<NativePublication> {
        self.push_from(
            &NativeFetchTarget::pin(project)?,
            store,
            name,
            revision,
            expected,
            key,
        )
    }

    pub fn push_from(
        &self,
        project: &NativeFetchTarget,
        store: &str,
        name: &RefName,
        revision: Id,
        expected: Option<RefValue>,
        key: &str,
    ) -> Result<NativePublication> {
        self.push_with(
            project,
            store,
            name,
            revision,
            Upload::Archive(expected),
            key,
        )
    }

    /// Publish the exact owning difference over the leased tip. Never retries with an archive.
    pub fn push_delta_from(
        &self,
        project: &NativeFetchTarget,
        store: &str,
        name: &RefName,
        revision: Id,
        expected: RefValue,
        key: &str,
    ) -> Result<NativePublication> {
        self.push_with(project, store, name, revision, Upload::Delta(expected), key)
    }

    fn push_with(
        &self,
        project: &NativeFetchTarget,
        store: &str,
        name: &RefName,
        revision: Id,
        upload: Upload,
        key: &str,
    ) -> Result<NativePublication> {
        self.require_store(store)?;
        check_request_key(key)?;
        let (expected, content_type) = match upload {
            Upload::Archive(lease) if self.format == Format::LargeHistory => (lease, LARGE_HISTORY),
            Upload::Archive(lease) => (lease, HISTORY),
            Upload::Delta(lease) if self.format == Format::LargeHistory => {
                (Some(lease), LARGE_DELTA)
            }
            Upload::Delta(lease) => (Some(lease), DELTA),
        };
        let query = encode(&PublishQuery {
            store: store.into(),
            key: key.into(),
            name: name.as_str().into(),
            revision: revision.to_string(),
            expected: expected.map(Into::into),
        })?;
        let repo = project.0.open(false)?;
        let file = spool(|file| {
            let mut limited = LimitedWriter {
                file,
                left: MAX_HISTORY,
                exceeded: false,
            };
            match upload {
                Upload::Archive(_) => {
                    repo.write_authored_history(revision, &mut limited, self.format)
                }
                Upload::Delta(lease) => {
                    let export = history_stream::Export::authored_as(&repo, revision, self.format)?;
                    let base = export.delta_base(&repo, lease.revision)?.ok_or_else(|| {
                        invalid("not a fast-forward: authored history does not own the peer's leased tip")
                    })?;
                    export.write_delta(&repo, &mut limited, base)
                }
            }
        })?;
        let length = file.metadata()?.len();
        let result: ResultWire = runtime()?.block_on(async {
            timeout(SESSION, async {
                let response = self
                    .exchange(PUSH, query, Some((file, length, content_type)), None)
                    .await?;
                read_json_response(response).await
            })
            .await?
        })?;
        let result = result.decode(key)?;
        match &result {
            NativePublication::Published(r)
                if r.name == *name && r.before == expected && r.after.revision == revision =>
            {
                Ok(result)
            }
            NativePublication::Stale {
                name: actual,
                observed,
            } if actual == name && *observed != expected => Ok(result),
            NativePublication::Retired { name: actual, .. } if actual == name => Ok(result),
            _ => Err(invalid(
                "native peer returned a different publication intent",
            )),
        }
    }

    fn control<T: serde::de::DeserializeOwned>(
        &self,
        route: &str,
        value: &impl Serialize,
    ) -> Result<T> {
        let body = encode(value)?;
        runtime()?.block_on(async {
            timeout(SESSION, async {
                let response = self.exchange(route, body, None, None).await?;
                read_json_response(response).await
            })
            .await?
        })
    }

    async fn exchange(
        &self,
        route: &str,
        body: Vec<u8>,
        upload: Option<(File, u64, &'static str)>,
        have: Option<Id>,
    ) -> Result<Response<h2::RecvStream>> {
        let tcp = timeout(IO_WAIT, TcpStream::connect(self.address.as_str())).await??;
        let tls = timeout(
            IO_WAIT,
            TlsConnector::from(self.tls.clone()).connect(self.server.clone(), tcp),
        )
        .await??;
        if tls.get_ref().1.alpn_protocol() != Some(b"h2") {
            return Err(invalid("native peer did not negotiate HTTP/2"));
        }
        let (sender, connection) = timeout(
            IO_WAIT,
            h2::client::Builder::new()
                .enable_push(false)
                .max_header_list_size(MAX_CONTROL as u32)
                .handshake(tls),
        )
        .await?
        .map_err(h2_error)?;
        // The per-exchange runtime owns the driver, including on error.
        tokio::spawn(connection);
        let uri = Uri::builder()
            .scheme("https")
            .authority(self.address.clone())
            .path_and_query(route)
            .build()
            .map_err(|_| invalid("invalid native peer HTTP authority"))?;
        let mut request = Request::builder().method(Method::POST).uri(uri);
        if matches!(route, ROUTE | LARGE_ROUTE | ANCESTOR | LARGE_ANCESTOR | REF)
            && let Some(store) = &self.store
        {
            request = request.header("avc-store", store);
        }
        if let Some(have) = have {
            request = if route == LARGE_ROUTE {
                request
                    .header(LARGE_HAVE, have.to_string())
                    .header(LARGE_DELTA_OFFER, "1")
            } else {
                request
                    .header("avc-have", have.to_string())
                    .header("avc-delta", "1")
            };
        }
        if let Some((_, length, format)) = &upload {
            let meta = URL_SAFE_NO_PAD.encode(&body);
            if meta.len() > MAX_CONTROL {
                return Err(invalid("native publication control size bound"));
            }
            request = request
                .header(header::CONTENT_TYPE, *format)
                .header(header::CONTENT_LENGTH, *length)
                .header("avc-intent", meta);
        } else {
            request = request
                .header(header::CONTENT_TYPE, CONTROL)
                .header(header::CONTENT_LENGTH, body.len());
        }
        let request = request
            .body(())
            .map_err(|_| invalid("invalid native peer control request"))?;
        let (response, mut request_body) = timeout(IO_WAIT, sender.ready())
            .await?
            .map_err(h2_error)?
            .send_request(request, false)
            .map_err(h2_error)?;
        tokio::pin!(response);
        let response = if let Some((file, length, _)) = upload {
            tokio::select! {
                sent = send_file(request_body, file, length) => {
                    match sent {
                        Ok(()) => response.await.map_err(h2_error)?,
                        Err(error) => match timeout(IO_WAIT, response).await {
                            Ok(Ok(answer)) if !answer.status().is_success() => answer,
                            _ => return Err(error),
                        },
                    }
                }
                early = &mut response => {
                    let early = early.map_err(h2_error)?;
                    if early.status().is_success() { return Err(invalid("premature native publication response")); }
                    early
                }
            }
        } else {
            request_body
                .send_data(Bytes::from(body), true)
                .map_err(h2_error)?;
            timeout(IO_WAIT, response).await?.map_err(h2_error)?
        };
        Ok(response)
    }
}

fn check_response(response: &Response<h2::RecvStream>, conflict: &'static str) -> Result<()> {
    if response.status() != StatusCode::OK {
        return Err(invalid(match response.status() {
            StatusCode::FORBIDDEN => "native peer access denied",
            StatusCode::NOT_FOUND => "no such native reference on the peer",
            StatusCode::GONE => "native peer reference is retired; ask the holder to reopen it",
            StatusCode::CONFLICT => conflict,
            StatusCode::PRECONDITION_FAILED => {
                "native peer store does not match the requested store"
            }
            StatusCode::SERVICE_UNAVAILABLE => {
                "native peer could not confirm durable storage; retry the status lookup"
            }
            StatusCode::PAYLOAD_TOO_LARGE => "peer history exceeds the native TLS transfer bound",
            _ => "native peer could not provide verified history",
        }));
    }
    Ok(())
}

async fn read_json_response<T: serde::de::DeserializeOwned>(
    response: Response<h2::RecvStream>,
) -> Result<T> {
    check_response(
        &response,
        "native publication request key was reused with different input",
    )?;
    let (parts, stream) = response.into_parts();
    read_json(&parts.headers, stream).await
}

/// The staged answer to an authenticated history request. Nothing has been admitted.
pub struct PullHistory {
    pin: RefValue,
    offered: Option<Id>,
    body: HistoryBody,
}

impl PullHistory {
    pub fn pin(&self) -> RefValue {
        self.pin
    }
}

fn history_pin(headers: &http::HeaderMap, store: Option<&str>) -> Result<RefValue> {
    if let Some(store) = store
        && header_str(headers, "avc-store").ok() != Some(store)
    {
        return Err(invalid("native peer did not confirm the bound store"));
    }
    RefValue::try_from(LeaseWire {
        revision: header_str(headers, "avc-revision")?.into(),
        generation: header_str(headers, "avc-generation")?
            .parse()
            .map_err(|_| invalid("invalid native peer generation"))?,
    })
}

async fn read_history(
    response: Response<h2::RecvStream>,
    name: &RefName,
    revision: Option<Id>,
    have: Have,
    store: Option<&str>,
    format: Format,
) -> Result<PullHistory> {
    check_response(&response, "peer reference does not match the requested pin")?;
    let (parts, stream) = response.into_parts();
    let headers = &parts.headers;
    let content_type = header_str(headers, "content-type")?;
    if matches!(have, Have::RequireDelta { .. })
        && !matches!(
            (format, content_type),
            (Format::History, DELTA) | (Format::LargeHistory, LARGE_DELTA)
        )
    {
        return Err(invalid(
            "peer did not supply a delta from the exact clone checkpoint",
        ));
    }
    let offered = have.revision();
    let (pin, body) = match (format, content_type) {
        (Format::History, HISTORY | DELTA)
        | (Format::LargeHistory, LARGE_HISTORY | LARGE_DELTA) => {
            let pin = history_pin(headers, store)?;
            if let Have::RequireDelta { tip, .. } = have
                && pin != tip
            {
                return Err(invalid("clone target changed after observation"));
            }
            let length = content_length(headers, MAX_HISTORY)?;
            if revision.is_some_and(|id| id != pin.revision) {
                return Err(invalid("native peer responded with the wrong history pin"));
            }
            let body = if matches!(content_type, DELTA | LARGE_DELTA) {
                let base = offered
                    .filter(|&id| id != pin.revision)
                    .ok_or_else(|| invalid("unsolicited history delta"))?;
                HistoryBody::Delta(receive_file(stream, length).await?, base, format)
            } else {
                HistoryBody::Archive(receive_file(stream, length).await?, format)
            };
            (pin, body)
        }
        (Format::History, CONTROL) | (Format::LargeHistory, LARGE_CUSTODY) if offered.is_some() => {
            let tip: VerifiedTip = read_json_as(headers, stream, content_type).await?;
            let pin = RefValue::try_from(tip.tip)?;
            check_store(&tip.store)?;
            if store.is_some_and(|store| store != tip.store) {
                return Err(invalid("native peer did not confirm the bound store"));
            }
            if tip.name != name.as_str()
                || offered != Some(pin.revision)
                || revision.is_some_and(|id| id != pin.revision)
            {
                return Err(invalid("peer verified a different reference or revision"));
            }
            let digest = blake3::Hash::from_hex(tip.custody_v1)
                .map_err(|_| invalid("invalid native history custody digest"))?;
            (pin, HistoryBody::Verified(digest, format))
        }
        _ => return Err(invalid("invalid native peer response type")),
    };
    Ok(PullHistory { pin, offered, body })
}

/// Keep the local receiver bound to the same store across a remote download.
pub struct NativeFetchTarget(ProjectPin);

impl NativeFetchTarget {
    pub fn pin(project: &Path) -> Result<Self> {
        let target = ProjectPin::new(project)?;
        target.open(false)?;
        Ok(Self(target))
    }

    pub fn peer_binding(&self) -> Result<Option<NativePeerBinding>> {
        Ok(self.configured_peer(None)?.map(|(_, binding)| binding))
    }

    /// Pin the attached branch's route and the authored head in one snapshot.
    pub fn configured_peer(
        &self,
        pull: Option<&BranchAdvanceBasis>,
    ) -> Result<Option<(Selection, NativePeerBinding)>> {
        self.0.configured_peer(pull)
    }

    pub fn add_peer(
        &self,
        endpoint: &str,
        config: &Path,
        name: Option<&RefName>,
    ) -> Result<NativePeerBinding> {
        self.0.add_peer(endpoint, config, name)
    }

    pub fn remove_peer(&self) -> Result<bool> {
        self.0.remove_peer()
    }

    pub fn branch_context(&self) -> Result<(Selection, Option<BranchName>)> {
        self.0.open(false)?.branch_context()
    }

    pub fn reference(&self, name: &RefName) -> Result<Option<RefValue>> {
        self.0.open(false)?.reference(name)
    }

    /// An equal tip skips archive transfer, not the incoming lease or local custody verification.
    pub fn receive_pull(
        self,
        history: PullHistory,
        name: &RefName,
        expected: Option<RefValue>,
        key: &str,
    ) -> Result<RefReceipt> {
        history.body.receive(
            &mut self.0.open(true)?,
            (history.pin.revision, history.offered),
            name,
            expected,
            key,
            || self.0.check(),
        )
    }

    pub fn receive(
        self,
        body: impl Read,
        name: &RefName,
        pin: RefValue,
        expected: Option<RefValue>,
        key: &str,
    ) -> Result<RefReceipt> {
        self.0
            .open(true)?
            .receive_peer_history(body, name, pin.revision, expected, key)
    }
}
