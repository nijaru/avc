use super::*;

/// The explicitly authenticated endpoint for one service, not a public URL or Git remote.
pub struct TlsPeer {
    address: http::uri::Authority,
    server: ServerName<'static>,
    tls: Arc<ClientConfig>,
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
        let (base, identity): (_, Identity) = config(tls_config)?;
        let tls = Arc::new(identity.client(&base)?);
        Ok(Self {
            address,
            server,
            tls,
        })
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
        clone_pinned(project, name, pin, file)
    }

    pub fn download(&self, name: &RefName, revision: Option<Id>) -> Result<(RefValue, File)> {
        let query = HistoryQuery {
            name: name.as_str().into(),
            revision: revision.map(|id| id.to_string()),
        };
        let body = encode(&query)?;
        runtime()?.block_on(async {
            timeout(SESSION, async {
                let response = self.exchange(ROUTE, body, None).await?;
                read_history(response, revision).await
            })
            .await?
        })
    }

    pub fn observe(&self, name: &RefName) -> Result<(String, Option<RefValue>)> {
        let answer: RefReply = self.control(
            REF,
            &HistoryQuery {
                name: name.as_str().into(),
                revision: None,
            },
        )?;
        check_store(&answer.store)?;
        Ok((answer.store, answer.tip.map(TryInto::try_into).transpose()?))
    }

    pub fn publication(&self, store: &str, key: &str) -> Result<NativePublication> {
        check_store(store)?;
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
        check_store(store)?;
        check_request_key(key)?;
        let query = encode(&PublishQuery {
            store: store.into(),
            key: key.into(),
            name: name.as_str().into(),
            revision: revision.to_string(),
            expected: expected.map(Into::into),
        })?;
        let project = ProjectPin::new(project)?;
        let repo = project.open(false)?;
        let file = spool(|file| {
            let mut limited = LimitedWriter {
                file,
                left: MAX_HISTORY,
                exceeded: false,
            };
            repo.write_authored_history(revision, &mut limited)
        })?;
        let length = file.metadata()?.len();
        let result: ResultWire = runtime()?.block_on(async {
            timeout(SESSION, async {
                let response = self.exchange(PUSH, query, Some((file, length))).await?;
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
                let response = self.exchange(route, body, None).await?;
                read_json_response(response).await
            })
            .await?
        })
    }

    async fn exchange(
        &self,
        route: &str,
        body: Vec<u8>,
        archive: Option<(File, u64)>,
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
        if let Some((_, length)) = &archive {
            let meta = URL_SAFE_NO_PAD.encode(&body);
            if meta.len() > MAX_CONTROL {
                return Err(invalid("native publication control size bound"));
            }
            request = request
                .header(header::CONTENT_TYPE, HISTORY)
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
        let response = if let Some((file, length)) = archive {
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

async fn read_history(
    response: Response<h2::RecvStream>,
    revision: Option<Id>,
) -> Result<(RefValue, File)> {
    check_response(&response, "peer reference does not match the requested pin")?;
    let headers = response.headers();
    let pin = RefValue {
        revision: header_str(headers, "avc-revision")?.parse::<Id>()?,
        generation: header_str(headers, "avc-generation")?
            .parse::<u64>()
            .map_err(|_| invalid("invalid native peer generation"))?,
    };
    if pin.generation == 0
        || pin.revision.kind != crate::REVISION_KIND
        || revision.is_some_and(|id| id != pin.revision)
    {
        return Err(invalid("native peer responded with the wrong history pin"));
    }
    if header_str(headers, "content-type")? != HISTORY {
        return Err(invalid("invalid native peer response type"));
    }
    let length = content_length(headers, MAX_HISTORY)?;
    Ok((pin, receive_file(response.into_body(), length).await?))
}

/// Keep the local receiver bound to the same store across a remote download.
pub struct NativeFetchTarget(ProjectPin);

impl NativeFetchTarget {
    pub fn pin(project: &Path) -> Result<Self> {
        let target = ProjectPin::new(project)?;
        target.open(false)?;
        Ok(Self(target))
    }

    pub fn reference(&self, name: &RefName) -> Result<Option<RefValue>> {
        self.0.open(false)?.reference(name)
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
