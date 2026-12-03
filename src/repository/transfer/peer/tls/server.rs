use super::*;

/// Serve one pinned native store with explicit certificate grants. Neither
/// reads nor publication access the current working files.
pub fn serve_native(
    project: &Path,
    tls_config: &Path,
    ready: impl FnOnce(SocketAddr) -> std::io::Result<()>,
) -> Result<()> {
    let (base, config): (_, ServiceConfig) = config(tls_config)?;
    archive_format(config.large_blob_history)?;
    if !(1..=128)
        .contains(&(config.readers.len() + config.writers.len() + config.maintainers.len()))
    {
        return Err(invalid(
            "native TLS service needs 1..=128 explicit certificate grants",
        ));
    }
    let allow = |paths: Vec<PathBuf>| -> Result<BTreeSet<[u8; 32]>> {
        let mut allowed = BTreeSet::new();
        for path in paths {
            let chain = certificates(&base.join(path))?;
            if !allowed.insert(*blake3::hash(chain[0].as_ref()).as_bytes()) {
                return Err(invalid("duplicate native TLS certificate in a grant"));
            }
        }
        Ok(allowed)
    };
    let readers = allow(config.readers)?;
    let writers = allow(config.writers)?;
    let maintainers = allow(config.maintainers)?;
    let primary = OpenTarget::resolve(project)?.primary;
    let project = ProjectPin::new(&primary)?;
    project.open(false)?;
    let service = Arc::new(Service {
        project,
        readers,
        writers,
        maintainers,
        large_blob_history: config.large_blob_history,
        write_gate: Arc::new(Mutex::new(())),
        tls: TlsAcceptor::from(Arc::new(config.tls.server(&base)?)),
    });
    runtime()?.block_on(async {
        let listener = TcpListener::bind(config.listen).await?;
        ready(listener.local_addr()?)?;
        service.serve(listener).await
    })
}

enum PublicationBody {
    Archive(Format),
    Delta(Format),
}

struct Service {
    project: ProjectPin,
    readers: BTreeSet<[u8; 32]>,
    writers: BTreeSet<[u8; 32]>,
    maintainers: BTreeSet<[u8; 32]>,
    large_blob_history: bool,
    // Open and receipt recovery fence SQLite's WAL. Don't contend with our
    // own writers for that checkpoint. This gate never waits on the network.
    write_gate: Arc<Mutex<()>>,
    tls: TlsAcceptor,
}

impl Service {
    async fn serve(self: Arc<Self>, listener: TcpListener) -> Result<()> {
        let slots = Arc::new(Semaphore::new(MAX_SESSIONS));
        loop {
            let permit = slots
                .clone()
                .acquire_owned()
                .await
                .map_err(|_| invalid("native service is stopped"))?;
            let (tcp, _) = listener.accept().await?;
            let service = self.clone();
            tokio::spawn(async move {
                // Session failures do not terminate the listener or return internal paths.
                let _ = timeout(SESSION, service.session(tcp, Arc::new(permit))).await;
            });
        }
    }

    async fn session(&self, tcp: TcpStream, slot: Arc<OwnedSemaphorePermit>) -> Result<()> {
        let tls = timeout(IO_WAIT, self.tls.accept(tcp)).await??;
        let session = tls.get_ref().1;
        if session.alpn_protocol() != Some(b"h2") {
            return Err(invalid("native peer did not negotiate HTTP/2"));
        }
        let principal = *blake3::hash(
            session
                .peer_certificates()
                .and_then(|chain| chain.first())
                .ok_or_else(|| invalid("missing verified native TLS certificate"))?
                .as_ref(),
        )
        .as_bytes();
        let mut connection = timeout(
            IO_WAIT,
            h2::server::Builder::new()
                .max_header_list_size(MAX_CONTROL as u32)
                .max_concurrent_streams(1)
                .max_send_buffer_size(CHUNK)
                .handshake(tls),
        )
        .await?
        .map_err(h2_error)?;
        let Some((request, respond)) = timeout(IO_WAIT, connection.accept())
            .await?
            .transpose()
            .map_err(h2_error)?
        else {
            return Ok(());
        };
        let work = self.respond(request, respond, principal, slot.clone());
        tokio::pin!(work);
        loop {
            tokio::select! {
                result = &mut work => { result?; break; }
                stream = connection.accept() => match stream.transpose().map_err(h2_error)? {
                    Some((_, mut respond)) => respond.send_reset(h2::Reason::REFUSED_STREAM),
                    None => return Ok(()),
                },
            }
        }
        connection.graceful_shutdown();
        timeout(IO_WAIT, poll_fn(|cx| connection.poll_closed(cx)))
            .await?
            .map_err(h2_error)
    }

    async fn respond(
        &self,
        request: Request<h2::RecvStream>,
        mut respond: h2::server::SendResponse<Bytes>,
        principal: [u8; 32],
        slot: Arc<OwnedSemaphorePermit>,
    ) -> Result<()> {
        let read = self.readers.contains(&principal);
        let write = self.writers.contains(&principal);
        let maintain = self.maintainers.contains(&principal);
        if !read && !write && !maintain {
            return send_error(&mut respond, StatusCode::FORBIDDEN);
        }
        if request.method() != Method::POST || request.uri().scheme_str() != Some("https") {
            return send_error(&mut respond, StatusCode::NOT_FOUND);
        }
        let route = request
            .uri()
            .path_and_query()
            .map(|p| p.as_str())
            .unwrap_or("");
        let ancestor = matches!(route, ANCESTOR | LARGE_ANCESTOR);
        if ((read || write) && route == REF && request.headers().contains_key("avc-store"))
            || (read
                && (ancestor
                    || (matches!(route, ROUTE | LARGE_ROUTE)
                        && request.headers().contains_key("avc-store"))))
        {
            match header_str(request.headers(), "avc-store") {
                Ok(store) if check_store(store).is_ok() => {
                    if store != self.project.store {
                        return send_error(&mut respond, StatusCode::PRECONDITION_FAILED);
                    }
                }
                _ => return send_error(&mut respond, StatusCode::BAD_REQUEST),
            }
        }
        match route {
            ROUTE if read => self.history(request, respond, slot, Format::History).await,
            LARGE_ROUTE if read && self.large_blob_history => {
                self.history(request, respond, slot, Format::LargeHistory)
                    .await
            }
            ANCESTOR if read => self.ancestor(request, respond, slot, Format::History).await,
            LARGE_ANCESTOR if read && self.large_blob_history => {
                self.ancestor(request, respond, slot, Format::LargeHistory)
                    .await
            }
            LARGE_ROUTE | LARGE_ANCESTOR if read => send_error(&mut respond, StatusCode::NOT_FOUND),
            REF if read || write => self.observe(request, respond, slot).await,
            REFS if read => self.references(request, respond, slot).await,
            STATUS if write => self.status(request, respond, principal, slot).await,
            PUSH if write => self.publish(request, respond, principal, slot).await,
            REF_STATE if maintain => self.ref_state(request, respond, slot).await,
            REF_LIFECYCLE if maintain => {
                self.ref_lifecycle(request, respond, principal, slot).await
            }
            ROUTE | LARGE_ROUTE | ANCESTOR | LARGE_ANCESTOR | REF | REFS | STATUS | PUSH
            | REF_STATE | REF_LIFECYCLE => send_error(&mut respond, StatusCode::FORBIDDEN),
            _ => send_error(&mut respond, StatusCode::NOT_FOUND),
        }
    }

    async fn observe(
        &self,
        request: Request<h2::RecvStream>,
        mut respond: Responder,
        slot: Arc<OwnedSemaphorePermit>,
    ) -> Result<()> {
        let name = match read_query(request).await {
            Ok((name, None)) => name,
            _ => return send_error(&mut respond, StatusCode::BAD_REQUEST),
        };
        let project = self.project.clone();
        let result = tokio::task::spawn_blocking(move || {
            let _slot = slot;
            let tip = project.open(false)?.reference(&name)?;
            Ok::<_, Error>(RefReply {
                store: project.store,
                tip: tip.map(Into::into),
            })
        })
        .await;
        match result {
            Ok(Ok(reply)) => send_json_with(&mut respond, &reply, |response| {
                let response = response.header(PUBLISH_DELTA, "1");
                if self.large_blob_history {
                    response
                        .header(PUBLISH_LARGE_HISTORY, "1")
                        .header(PUBLISH_LARGE_DELTA, "1")
                } else {
                    response
                }
            }),
            Ok(Err(Error::ReferenceRetired(_))) => send_error(&mut respond, StatusCode::GONE),
            _ => send_error(&mut respond, StatusCode::INTERNAL_SERVER_ERROR),
        }
    }

    async fn references(
        &self,
        request: Request<h2::RecvStream>,
        mut respond: Responder,
        slot: Arc<OwnedSemaphorePermit>,
    ) -> Result<()> {
        let (parts, body) = request.into_parts();
        let query: RefListQuery = match read_json(&parts.headers, body).await {
            Ok(query) => query,
            Err(_) => return send_error(&mut respond, StatusCode::BAD_REQUEST),
        };
        let after = query
            .after
            .as_deref()
            .map(str::parse::<RefName>)
            .transpose();
        let (Ok(after), Ok(())) = (after, check_page_limit(query.limit)) else {
            return send_error(&mut respond, StatusCode::BAD_REQUEST);
        };
        if let Some(store) = &query.store {
            if check_store(store).is_err() {
                return send_error(&mut respond, StatusCode::BAD_REQUEST);
            }
            if *store != self.project.store {
                return send_error(&mut respond, StatusCode::PRECONDITION_FAILED);
            }
        }
        let project = self.project.clone();
        let result = tokio::task::spawn_blocking(move || {
            let _slot = slot;
            let refs = project
                .open(false)?
                .references(after.as_ref(), query.limit + 1)?;
            project.check()?;
            let mut reply = RefListReply {
                store: project.store,
                refs: Vec::new(),
                more: refs.len() > query.limit,
            };
            // Count the serialized entries, not their UTF-8 name lengths. The
            // empty envelope with more=false is one byte longer than true.
            let mut len = encode(&reply)?.len() + usize::from(reply.more);
            for entry in refs.into_iter().take(query.limit) {
                let wire = NamedRefWire {
                    name: entry.name.as_str().into(),
                    tip: entry.value.into(),
                };
                len += encode(&wire)?.len() + usize::from(!reply.refs.is_empty());
                if len > MAX_CONTROL {
                    reply.more = true;
                    break;
                }
                reply.refs.push(wire);
            }
            if reply.more && reply.refs.is_empty() {
                return Err(invalid("native peer reference does not fit on a page"));
            }
            Ok(reply)
        })
        .await;
        match result {
            Ok(Ok(reply)) => send_json(&mut respond, &reply),
            _ => send_error(&mut respond, StatusCode::INTERNAL_SERVER_ERROR),
        }
    }

    async fn ref_state(
        &self,
        request: Request<h2::RecvStream>,
        mut respond: Responder,
        slot: Arc<OwnedSemaphorePermit>,
    ) -> Result<()> {
        let (parts, body) = request.into_parts();
        let Ok(query) = read_json::<RefStateQuery>(&parts.headers, body).await else {
            return send_error(&mut respond, StatusCode::BAD_REQUEST);
        };
        let Ok(name) = query.name.parse::<RefName>() else {
            return send_error(&mut respond, StatusCode::BAD_REQUEST);
        };
        if let Some(store) = query.store {
            if check_store(&store).is_err() {
                return send_error(&mut respond, StatusCode::BAD_REQUEST);
            }
            if store != self.project.store {
                return send_error(&mut respond, StatusCode::PRECONDITION_FAILED);
            }
        }
        let project = self.project.clone();
        let result = tokio::task::spawn_blocking(move || {
            let _slot = slot;
            let state = project.open(false)?.reference_state(&name)?;
            project.check()?;
            Ok::<_, Error>(RefStateReply {
                store: project.store,
                name: query.name,
                state: state.into(),
            })
        })
        .await;
        match result {
            Ok(Ok(reply)) => send_json(&mut respond, &reply),
            _ => send_error(&mut respond, StatusCode::INTERNAL_SERVER_ERROR),
        }
    }

    async fn ref_lifecycle(
        &self,
        request: Request<h2::RecvStream>,
        mut respond: Responder,
        principal: [u8; 32],
        slot: Arc<OwnedSemaphorePermit>,
    ) -> Result<()> {
        let (parts, body) = request.into_parts();
        let Ok(query) = read_json::<LifecycleQuery>(&parts.headers, body).await else {
            return send_error(&mut respond, StatusCode::BAD_REQUEST);
        };
        let (Ok(name), Ok(expected), Ok(()), Ok(())) = (
            query.name.parse::<RefName>(),
            RefValue::try_from(query.expected),
            check_request_key(&query.key),
            check_store(&query.store),
        ) else {
            return send_error(&mut respond, StatusCode::BAD_REQUEST);
        };
        if query.store != self.project.store {
            return send_error(&mut respond, StatusCode::PRECONDITION_FAILED);
        }
        let project = self.project.clone();
        let gate = self.write_gate.clone();
        let result = tokio::task::spawn_blocking(move || {
            let _slot = slot;
            let _gate = gate
                .lock()
                .map_err(|_| invalid("native write worker failed"))?;
            let receipt = project.open(true)?.change_native_ref(&LifecycleRequest {
                principal: &principal,
                key: &query.key,
                name: &name,
                action: query.action,
                expected,
            })?;
            project.check()?;
            Ok::<_, Error>(RefStateReply {
                store: project.store,
                name: query.name,
                state: query.action.state(receipt.after).into(),
            })
        })
        .await;
        match result {
            Ok(Ok(reply)) => send_json(&mut respond, &reply),
            Ok(Err(Error::RequestKeyReuse(_))) => send_error(&mut respond, StatusCode::CONFLICT),
            Ok(Err(
                Error::StaleReference { .. }
                | Error::ReferenceRetired(_)
                | Error::GitUpstreamRequiresFetch(_)
                | Error::Invalid(_)
                | Error::Limit(_),
            )) => send_error(&mut respond, StatusCode::UNPROCESSABLE_ENTITY),
            Ok(Err(Error::DurabilityPending)) => {
                send_error(&mut respond, StatusCode::SERVICE_UNAVAILABLE)
            }
            _ => send_error(&mut respond, StatusCode::INTERNAL_SERVER_ERROR),
        }
    }

    async fn status(
        &self,
        request: Request<h2::RecvStream>,
        mut respond: Responder,
        principal: [u8; 32],
        slot: Arc<OwnedSemaphorePermit>,
    ) -> Result<()> {
        let (parts, body) = request.into_parts();
        let query: StatusQuery = match read_json(&parts.headers, body).await {
            Ok(query) => query,
            Err(_) => return send_error(&mut respond, StatusCode::BAD_REQUEST),
        };
        if query.store != self.project.store {
            return send_error(&mut respond, StatusCode::PRECONDITION_FAILED);
        }
        if check_request_key(&query.key).is_err() {
            return send_error(&mut respond, StatusCode::BAD_REQUEST);
        }
        let project = self.project.clone();
        let gate = self.write_gate.clone();
        let result = tokio::task::spawn_blocking(move || {
            let _slot = slot;
            let _gate = gate
                .lock()
                .map_err(|_| invalid("native publication worker failed"))?;
            project
                .open(true)?
                .publication_status(&principal, &query.key)
        })
        .await;
        match result {
            Ok(Ok(reply)) => send_json(&mut respond, &ResultWire::from(reply)),
            _ => send_error(&mut respond, StatusCode::INTERNAL_SERVER_ERROR),
        }
    }

    async fn publish(
        &self,
        request: Request<h2::RecvStream>,
        mut respond: Responder,
        principal: [u8; 32],
        slot: Arc<OwnedSemaphorePermit>,
    ) -> Result<()> {
        let (parts, body) = request.into_parts();
        let parsed = (|| {
            let encoding = match header_str(&parts.headers, "content-type")? {
                HISTORY => PublicationBody::Archive(Format::History),
                LARGE_HISTORY if self.large_blob_history => {
                    PublicationBody::Archive(Format::LargeHistory)
                }
                DELTA => PublicationBody::Delta(Format::History),
                LARGE_DELTA if self.large_blob_history => {
                    PublicationBody::Delta(Format::LargeHistory)
                }
                _ => return Err(invalid("invalid native publication type")),
            };
            let meta = header_str(&parts.headers, "avc-intent")?;
            let json = URL_SAFE_NO_PAD
                .decode(meta)
                .map_err(|_| invalid("invalid native publication metadata"))?;
            let query: PublishQuery = parse(&json)?;
            check_request_key(&query.key)?;
            let name = query.name.parse::<RefName>()?;
            let rev = query.revision.parse::<Id>()?;
            if rev.kind != crate::REVISION_KIND {
                return Err(invalid("invalid native publication revision"));
            }
            let expected = query.expected.map(TryInto::try_into).transpose()?;
            if matches!(encoding, PublicationBody::Delta(_))
                && expected.is_none_or(|base: RefValue| base.revision == rev)
            {
                return Err(invalid("publication delta needs a strict leased base"));
            }
            Ok((query.store, query.key, name, rev, expected, encoding))
        })();
        let Ok((store, key, name, revision, expected, encoding)) = parsed else {
            return send_error(&mut respond, StatusCode::BAD_REQUEST);
        };
        if store != self.project.store {
            return send_error(&mut respond, StatusCode::PRECONDITION_FAILED);
        }
        let length = match content_length(&parts.headers, MAX_HISTORY) {
            Ok(length) => length,
            Err(_) => return send_error(&mut respond, StatusCode::PAYLOAD_TOO_LARGE),
        };
        let file = match receive_file(body, length).await {
            Ok(file) => file,
            Err(_) => return send_error(&mut respond, StatusCode::BAD_REQUEST),
        };
        let project = self.project.clone();
        let gate = self.write_gate.clone();
        let result = tokio::task::spawn_blocking(move || {
            let _slot = slot;
            let _gate = gate
                .lock()
                .map_err(|_| invalid("native publication worker failed"))?;
            let request = Publication {
                principal: &principal,
                key: &key,
                name: &name,
                revision,
                expected,
            };
            let mut repo = project.open(true)?;
            match encoding {
                PublicationBody::Archive(format) => {
                    repo.receive_publication(file, &request, format)
                }
                PublicationBody::Delta(format) => {
                    repo.receive_publication_delta(file, &request, format)
                }
            }
        })
        .await;
        match result {
            Ok(Ok(reply)) => send_json(&mut respond, &ResultWire::from(Some(reply))),
            Ok(Err(Error::RequestKeyReuse(_))) => send_error(&mut respond, StatusCode::CONFLICT),
            Ok(Err(Error::DurabilityPending)) => {
                send_error(&mut respond, StatusCode::SERVICE_UNAVAILABLE)
            }
            _ => send_error(&mut respond, StatusCode::INTERNAL_SERVER_ERROR),
        }
    }

    async fn ancestor(
        &self,
        request: Request<h2::RecvStream>,
        mut respond: Responder,
        slot: Arc<OwnedSemaphorePermit>,
        format: Format,
    ) -> Result<()> {
        let (parts, body) = request.into_parts();
        let Ok(query) = read_json::<AncestorQuery>(&parts.headers, body).await else {
            return send_error(&mut respond, StatusCode::BAD_REQUEST);
        };
        let (Ok(name), Ok(pin), Ok(ancestor)) = (
            query.name.parse::<RefName>(),
            RefValue::try_from(query.tip),
            query.ancestor.map(|id| id.parse::<Id>()).transpose(),
        ) else {
            return send_error(&mut respond, StatusCode::BAD_REQUEST);
        };
        if ancestor.is_some_and(|id| id.kind != crate::REVISION_KIND || id == pin.revision) {
            return send_error(&mut respond, StatusCode::BAD_REQUEST);
        }
        let project = self.project.clone();
        let result = tokio::task::spawn_blocking(move || {
            let _slot = slot;
            let failed = |_| StatusCode::INTERNAL_SERVER_ERROR;
            let repo = project.open(false).map_err(failed)?;
            if repo.reference(&name).map_err(|error| match error {
                Error::ReferenceRetired(_) => StatusCode::GONE,
                _ => StatusCode::INTERNAL_SERVER_ERROR,
            })? != Some(pin)
            {
                return Err(StatusCode::CONFLICT);
            }
            let target =
                history_stream::Export::authored_as(&repo, pin.revision, format).map_err(failed)?;
            let history = match ancestor {
                Some(ancestor) => target
                    .into_ancestor(&repo, ancestor)
                    .map_err(failed)?
                    .ok_or(StatusCode::UNPROCESSABLE_ENTITY)?,
                None => target
                    .fit_checkpoint(&repo, MAX_HISTORY)
                    .map_err(failed)?
                    .ok_or(StatusCode::PAYLOAD_TOO_LARGE)?,
            };
            let (file, length) = stage_history(|writer| history.write(&repo, writer))?;
            project.check().map_err(failed)?;
            Ok((file, length))
        })
        .await;
        match result {
            Ok(Ok((file, length))) => {
                let content_type = if format == Format::LargeHistory {
                    LARGE_HISTORY
                } else {
                    HISTORY
                };
                self.send_history_file(respond, pin, file, length, content_type)
                    .await
            }
            Ok(Err(status)) => send_error(&mut respond, status),
            Err(_) => send_error(&mut respond, StatusCode::INTERNAL_SERVER_ERROR),
        }
    }

    async fn history(
        &self,
        request: Request<h2::RecvStream>,
        mut respond: Responder,
        slot: Arc<OwnedSemaphorePermit>,
        format: Format,
    ) -> Result<()> {
        let have_header = if format == Format::LargeHistory {
            LARGE_HAVE
        } else {
            "avc-have"
        };
        let delta_header = if format == Format::LargeHistory {
            LARGE_DELTA_OFFER
        } else {
            "avc-delta"
        };
        if (format == Format::LargeHistory
            && (request.headers().contains_key("avc-have")
                || request.headers().contains_key("avc-delta")))
            || (format == Format::History
                && (request.headers().contains_key(LARGE_HAVE)
                    || request.headers().contains_key(LARGE_DELTA_OFFER)))
        {
            return send_error(&mut respond, StatusCode::BAD_REQUEST);
        }
        let have = if request.headers().contains_key(have_header) {
            match header_str(request.headers(), have_header).and_then(|s| Ok(s.parse::<Id>()?)) {
                Ok(id) if id.kind == crate::REVISION_KIND => Some(id),
                _ => return send_error(&mut respond, StatusCode::BAD_REQUEST),
            }
        } else {
            None
        };
        let delta = if request.headers().contains_key(delta_header) {
            if have.is_none() || !matches!(header_str(request.headers(), delta_header), Ok("1")) {
                return send_error(&mut respond, StatusCode::BAD_REQUEST);
            }
            have
        } else {
            None
        };
        let (name, revision) = match read_query(request).await {
            Ok(query) => query,
            Err(_) => return send_error(&mut respond, StatusCode::BAD_REQUEST),
        };
        let project = self.project.clone();
        let result = tokio::task::spawn_blocking(move || {
            let _slot = slot;
            let failed = |error| match error {
                Error::ReferenceRetired(_) => StatusCode::GONE,
                _ => StatusCode::INTERNAL_SERVER_ERROR,
            };
            let repo = project.open(false).map_err(failed)?;
            let pin = repo
                .reference(&name)
                .map_err(failed)?
                .ok_or(StatusCode::NOT_FOUND)?;
            if revision.is_some_and(|id| id != pin.revision) {
                return Err(StatusCode::CONFLICT);
            }
            let history = repo
                .prepare_named_history(&name, pin, format)
                .map_err(failed)?;
            if have == Some(pin.revision) {
                let custody = history.descriptor().map_err(failed)?;
                project.check().map_err(failed)?;
                return Ok(HistoryResponse::Verified(VerifiedTip {
                    store: project.store,
                    name: name.as_str().into(),
                    tip: pin.into(),
                    custody_v1: custody.to_string(),
                }));
            }
            let base = delta
                .map(|base| history.delta_base(&repo, base))
                .transpose()
                .map_err(failed)?
                .flatten();
            let content_type = match (format, base.is_some()) {
                (Format::LargeHistory, true) => LARGE_DELTA,
                (Format::LargeHistory, false) => LARGE_HISTORY,
                (_, true) => DELTA,
                (_, false) => HISTORY,
            };
            let (file, length) = stage_history(|writer| match base {
                Some(base) => history.write_delta(&repo, writer, base),
                None => history.write(&repo, writer),
            })?;
            project.check().map_err(failed)?;
            Ok(HistoryResponse::File(pin, file, length, content_type))
        })
        .await;
        let (pin, file, length, content_type) = match result {
            Ok(Ok(HistoryResponse::Verified(tip))) if format == Format::LargeHistory => {
                return send_json_as(&mut respond, &tip, LARGE_CUSTODY, |response| response);
            }
            Ok(Ok(HistoryResponse::Verified(tip))) => return send_json(&mut respond, &tip),
            Ok(Ok(HistoryResponse::File(pin, file, length, content_type))) => {
                (pin, file, length, content_type)
            }
            Ok(Err(status)) => return send_error(&mut respond, status),
            Err(_) => return send_error(&mut respond, StatusCode::INTERNAL_SERVER_ERROR),
        };
        self.send_history_file(respond, pin, file, length, content_type)
            .await
    }

    async fn send_history_file(
        &self,
        mut respond: Responder,
        pin: RefValue,
        file: File,
        length: u64,
        content_type: &'static str,
    ) -> Result<()> {
        let response = Response::builder()
            .header(header::CONTENT_TYPE, content_type)
            .header(header::CONTENT_LENGTH, length)
            .header("avc-revision", pin.revision.to_string())
            .header("avc-generation", pin.generation)
            .header("avc-store", &self.project.store)
            .body(())
            .map_err(|_| invalid("invalid native peer response"))?;
        let stream = respond.send_response(response, false).map_err(h2_error)?;
        send_file(stream, file, length).await
    }
}

fn stage_history(
    write: impl FnOnce(&mut LimitedWriter<'_>) -> Result<()>,
) -> std::result::Result<(File, u64), StatusCode> {
    let mut file = tempfile::tempfile().map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let mut limited = LimitedWriter {
        file: &mut file,
        left: MAX_HISTORY,
        exceeded: false,
    };
    if write(&mut limited).is_err() {
        return Err(if limited.exceeded {
            StatusCode::PAYLOAD_TOO_LARGE
        } else {
            StatusCode::INTERNAL_SERVER_ERROR
        });
    }
    let length = MAX_HISTORY - limited.left;
    file.rewind()
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    Ok((file, length))
}

enum HistoryResponse {
    Verified(VerifiedTip),
    File(RefValue, File, u64, &'static str),
}

type Responder = h2::server::SendResponse<Bytes>;

fn send_error(respond: &mut Responder, status: StatusCode) -> Result<()> {
    let mut response = Response::new(());
    *response.status_mut() = status;
    respond
        .send_response(response, true)
        .map(drop)
        .map_err(h2_error)
}

fn send_json(respond: &mut Responder, value: &impl Serialize) -> Result<()> {
    send_json_with(respond, value, |response| response)
}

fn send_json_with(
    respond: &mut Responder,
    value: &impl Serialize,
    headers: impl FnOnce(http::response::Builder) -> http::response::Builder,
) -> Result<()> {
    send_json_as(respond, value, CONTROL, headers)
}

fn send_json_as(
    respond: &mut Responder,
    value: &impl Serialize,
    content_type: &str,
    headers: impl FnOnce(http::response::Builder) -> http::response::Builder,
) -> Result<()> {
    let bytes = encode(value)?;
    let response = headers(Response::builder())
        .header(header::CONTENT_TYPE, content_type)
        .header(header::CONTENT_LENGTH, bytes.len())
        .body(())
        .map_err(|_| invalid("invalid native control response"))?;
    respond
        .send_response(response, false)
        .map_err(h2_error)?
        .send_data(Bytes::from(bytes), true)
        .map_err(h2_error)
}
