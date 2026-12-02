//! One-repository, authenticated complete-history reads. No peer-supplied paths.
use super::*;
use bytes::Bytes;
use http::{Method, Request, Response, StatusCode, Uri, header};
use rustls::{
    ClientConfig, RootCertStore, ServerConfig,
    pki_types::{CertificateDer, PrivateKeyDer, ServerName, pem::PemObject},
    server::WebPkiClientVerifier,
};
use serde::{Deserialize, Serialize};
use std::{future::poll_fn, net::SocketAddr, sync::Arc, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    runtime::Runtime,
    sync::{OwnedSemaphorePermit, Semaphore},
    time::timeout,
};
use tokio_rustls::{TlsAcceptor, TlsConnector};

const ROUTE: &str = "/v1/history";
const CONTROL: &str = "application/json";
const HISTORY: &str = "application/octet-stream";
const MAX_CONTROL: usize = 8192;
const MAX_CONFIG: u64 = 64 * 1024;
const MAX_PEM: u64 = 1024 * 1024;
const MAX_HISTORY: u64 = 1024 * 1024 * 1024;
const MAX_SESSIONS: usize = 4;
const CHUNK: usize = 32 * 1024;
const IO_WAIT: Duration = Duration::from_secs(15);
const SESSION: Duration = Duration::from_secs(300);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Identity {
    ca: PathBuf,
    certificate: PathBuf,
    key: PathBuf,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ServiceConfig {
    listen: SocketAddr,
    tls: Identity,
    readers: Vec<PathBuf>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct HistoryQuery {
    name: String,
    revision: Option<String>,
}

fn bounded_file(path: &Path, max: u64) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    File::open(path)?.take(max + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > max {
        return Err(invalid(
            "native TLS config or credential exceeds its size bound",
        ));
    }
    Ok(bytes)
}

fn config<T: serde::de::DeserializeOwned>(path: &Path) -> Result<(PathBuf, T)> {
    let path = path.canonicalize()?;
    let bytes = bounded_file(&path, MAX_CONFIG)?;
    let parsed =
        serde_json::from_slice(&bytes).map_err(|_| invalid("invalid native TLS config"))?;
    Ok((parent(&path).to_path_buf(), parsed))
}

fn certificates(path: &Path) -> Result<Vec<CertificateDer<'static>>> {
    let bytes = bounded_file(path, MAX_PEM)?;
    let certs = CertificateDer::pem_slice_iter(&bytes)
        .collect::<std::result::Result<Vec<_>, _>>()
        .map_err(|_| invalid("invalid native TLS certificate PEM"))?;
    if certs.is_empty() {
        return Err(invalid("native TLS requires explicit certificates"));
    }
    Ok(certs)
}

impl Identity {
    fn roots(&self, base: &Path) -> Result<RootCertStore> {
        let mut roots = RootCertStore::empty();
        for certificate in certificates(&base.join(&self.ca))? {
            roots
                .add(certificate)
                .map_err(|_| invalid("invalid native TLS CA"))?;
        }
        Ok(roots)
    }

    fn chain(&self, base: &Path) -> Result<Vec<CertificateDer<'static>>> {
        certificates(&base.join(&self.certificate))
    }

    fn private_key(&self, base: &Path) -> Result<PrivateKeyDer<'static>> {
        let bytes = bounded_file(&base.join(&self.key), MAX_PEM)?;
        let mut keys = PrivateKeyDer::pem_slice_iter(&bytes);
        let key = keys
            .next()
            .transpose()
            .map_err(|_| invalid("invalid native TLS key"))?;
        match (key, keys.next()) {
            (Some(key), None) => Ok(key),
            _ => Err(invalid("native TLS requires exactly one private key")),
        }
    }

    fn client(&self, base: &Path) -> Result<ClientConfig> {
        let mut tls =
            ClientConfig::builder_with_provider(rustls::crypto::ring::default_provider().into())
                .with_protocol_versions(&[&rustls::version::TLS13])
                .map_err(tls_configuration)?
                .with_root_certificates(self.roots(base)?)
                .with_client_auth_cert(self.chain(base)?, self.private_key(base)?)
                .map_err(tls_configuration)?;
        tls.alpn_protocols = vec![b"h2".to_vec()];
        Ok(tls)
    }

    fn server(&self, base: &Path) -> Result<ServerConfig> {
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let clients =
            WebPkiClientVerifier::builder_with_provider(self.roots(base)?.into(), provider.clone())
                .build()
                .map_err(|_| invalid("invalid native TLS client CA"))?;
        let mut tls = ServerConfig::builder_with_provider(provider)
            .with_protocol_versions(&[&rustls::version::TLS13])
            .map_err(tls_configuration)?
            .with_client_cert_verifier(clients)
            .with_single_cert(self.chain(base)?, self.private_key(base)?)
            .map_err(tls_configuration)?;
        tls.alpn_protocols = vec![b"h2".to_vec()];
        Ok(tls)
    }
}

fn tls_configuration(_: rustls::Error) -> Error {
    invalid("invalid native TLS certificate, key or protocol configuration")
}

fn h2_error(error: h2::Error) -> Error {
    Error::Io(std::io::Error::other(error))
}

impl From<tokio::time::error::Elapsed> for Error {
    fn from(_: tokio::time::error::Elapsed) -> Self {
        Error::Io(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "native peer deadline expired",
        ))
    }
}

fn runtime() -> Result<Runtime> {
    Ok(tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?)
}

#[derive(Clone)]
struct ProjectPin {
    project: PathBuf,
    database: [u8; 16],
}

impl ProjectPin {
    fn new(project: &Path) -> Result<Self> {
        let project = project.canonicalize()?;
        let database = Endpoints::identity(&project)?;
        Ok(Self { project, database })
    }

    fn check(&self) -> Result<()> {
        if Endpoints::identity(&self.project)? != self.database {
            return Err(invalid("native project changed during exchange"));
        }
        Ok(())
    }

    fn open(&self, write: bool) -> Result<Repository> {
        self.check()?;
        let repo = if write {
            Repository::open(&self.project)?
        } else {
            Repository::open_for_inspection(&self.project)?
        };
        self.check()?;
        Ok(repo)
    }
}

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
        let body = serde_json::to_vec(&query).map_err(|_| invalid("invalid history query"))?;
        runtime()?.block_on(async { timeout(SESSION, self.request(body, revision)).await? })
    }

    async fn request(&self, body: Vec<u8>, revision: Option<Id>) -> Result<(RefValue, File)> {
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
        let driver = tokio::spawn(connection);
        let uri = Uri::builder()
            .scheme("https")
            .authority(self.address.clone())
            .path_and_query(ROUTE)
            .build()
            .map_err(|_| invalid("invalid native peer HTTP authority"))?;
        let request = Request::builder()
            .method(Method::POST)
            .uri(uri)
            .header(header::CONTENT_TYPE, CONTROL)
            .header(header::CONTENT_LENGTH, body.len())
            .body(())
            .map_err(|_| invalid("invalid native peer control request"))?;
        let (response, mut request_body) = timeout(IO_WAIT, sender.ready())
            .await?
            .map_err(h2_error)?
            .send_request(request, false)
            .map_err(h2_error)?;
        request_body
            .send_data(Bytes::from(body), true)
            .map_err(h2_error)?;
        let response = response.await.map_err(h2_error)?;
        if response.status() != StatusCode::OK {
            return Err(invalid(match response.status() {
                StatusCode::FORBIDDEN => "native peer access denied",
                StatusCode::NOT_FOUND => "no such native reference on the peer",
                StatusCode::CONFLICT => "peer reference does not match the requested pin",
                StatusCode::PAYLOAD_TOO_LARGE => {
                    "peer history exceeds the native TLS transfer bound"
                }
                _ => "native peer could not provide verified history",
            }));
        }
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
        let mut file = tokio::fs::File::from_std(tempfile::tempfile()?);
        let mut stream = response.into_body();
        let mut read = 0u64;
        while let Some(chunk) = timeout(IO_WAIT, stream.data()).await? {
            let chunk = chunk.map_err(h2_error)?;
            read += chunk.len() as u64;
            if read > length {
                return Err(invalid("native peer sent surplus history bytes"));
            }
            file.write_all(&chunk).await?;
            stream
                .flow_control()
                .release_capacity(chunk.len())
                .map_err(h2_error)?;
        }
        if read != length
            || timeout(IO_WAIT, stream.trailers())
                .await?
                .map_err(h2_error)?
                .is_some()
        {
            return Err(invalid("incomplete native peer history response"));
        }
        file.flush().await?;
        let mut file = file.into_std().await;
        file.rewind()?;
        driver.abort();
        Ok((pin, file))
    }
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

/// Serve only native named history from one pinned local repository. This
/// initial read endpoint cannot mutate the store or inspect its live files.
pub fn serve_native(
    project: &Path,
    tls_config: &Path,
    ready: impl FnOnce(SocketAddr) -> std::io::Result<()>,
) -> Result<()> {
    let (base, config): (_, ServiceConfig) = config(tls_config)?;
    if config.readers.is_empty() || config.readers.len() > 128 {
        return Err(invalid(
            "native TLS service needs 1..=128 explicit reader certificates",
        ));
    }
    let mut readers = BTreeSet::new();
    for reader in config.readers {
        let chain = certificates(&base.join(reader))?;
        if !readers.insert(*blake3::hash(chain[0].as_ref()).as_bytes()) {
            return Err(invalid("duplicate native TLS reader certificate"));
        }
    }
    let primary = OpenTarget::resolve(project)?.primary;
    let project = ProjectPin::new(&primary)?;
    project.open(false)?;
    let service = Arc::new(Service {
        project,
        readers,
        tls: TlsAcceptor::from(Arc::new(config.tls.server(&base)?)),
    });
    runtime()?.block_on(async {
        let listener = TcpListener::bind(config.listen).await?;
        ready(listener.local_addr()?)?;
        service.serve(listener).await
    })
}

struct Service {
    project: ProjectPin,
    readers: BTreeSet<[u8; 32]>,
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
        let reader = session
            .peer_certificates()
            .and_then(|chain| chain.first())
            .is_some_and(|leaf| {
                self.readers
                    .contains(blake3::hash(leaf.as_ref()).as_bytes())
            });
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
        let work = self.respond(request, respond, reader, slot.clone());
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
        reader: bool,
        slot: Arc<OwnedSemaphorePermit>,
    ) -> Result<()> {
        let send_error = |respond: &mut h2::server::SendResponse<Bytes>, status| {
            let mut response = Response::new(());
            *response.status_mut() = status;
            respond
                .send_response(response, true)
                .map(drop)
                .map_err(h2_error)
        };
        if !reader {
            return send_error(&mut respond, StatusCode::FORBIDDEN);
        }
        if request.method() != Method::POST
            || request.uri().scheme_str() != Some("https")
            || request.uri().path_and_query().map(|p| p.as_str()) != Some(ROUTE)
        {
            return send_error(&mut respond, StatusCode::NOT_FOUND);
        }
        let (name, revision) = match read_query(request).await {
            Ok(query) => query,
            Err(_) => return send_error(&mut respond, StatusCode::BAD_REQUEST),
        };
        let project = self.project.clone();
        let result = tokio::task::spawn_blocking(move || {
            let _slot = slot;
            let failed = |_| StatusCode::INTERNAL_SERVER_ERROR;
            let repo = project.open(false).map_err(failed)?;
            let pin = repo
                .reference(&name)
                .map_err(failed)?
                .ok_or(StatusCode::NOT_FOUND)?;
            if revision.is_some_and(|id| id != pin.revision) {
                return Err(StatusCode::CONFLICT);
            }
            let mut file = tempfile::tempfile().map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
            let mut limited = LimitedWriter {
                file: &mut file,
                left: MAX_HISTORY,
                exceeded: false,
            };
            if repo.write_named_history(&name, pin, &mut limited).is_err() {
                return Err(if limited.exceeded {
                    StatusCode::PAYLOAD_TOO_LARGE
                } else {
                    StatusCode::INTERNAL_SERVER_ERROR
                });
            }
            project.check().map_err(failed)?;
            let length = MAX_HISTORY - limited.left;
            file.rewind()
                .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
            Ok((pin, file, length))
        })
        .await;
        let (pin, file, length) = match result {
            Ok(Ok(history)) => history,
            Ok(Err(status)) => return send_error(&mut respond, status),
            Err(_) => return send_error(&mut respond, StatusCode::INTERNAL_SERVER_ERROR),
        };
        let response = Response::builder()
            .header(header::CONTENT_TYPE, HISTORY)
            .header(header::CONTENT_LENGTH, length)
            .header("avc-revision", pin.revision.to_string())
            .header("avc-generation", pin.generation)
            .body(())
            .map_err(|_| invalid("invalid native peer response"))?;
        let stream = respond.send_response(response, false).map_err(h2_error)?;
        send_file(stream, file, length).await
    }
}

struct LimitedWriter<'a> {
    file: &'a mut File,
    left: u64,
    exceeded: bool,
}

impl Write for LimitedWriter<'_> {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if bytes.len() as u64 > self.left {
            self.exceeded = true;
            return Err(std::io::Error::other("native peer history size bound"));
        }
        let written = self.file.write(bytes)?;
        self.left -= written as u64;
        Ok(written)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.file.flush()
    }
}

async fn send_file(mut stream: h2::SendStream<Bytes>, file: File, mut left: u64) -> Result<()> {
    let mut file = tokio::fs::File::from_std(file);
    let mut bytes = vec![0; CHUNK];
    while left > 0 {
        stream.reserve_capacity(left.min(CHUNK as u64) as usize);
        let capacity = timeout(IO_WAIT, poll_fn(|cx| stream.poll_capacity(cx)))
            .await?
            .ok_or_else(|| invalid("native peer stopped receiving history"))?
            .map_err(h2_error)?;
        let take = capacity.min(CHUNK).min(left as usize);
        if take == 0 {
            continue;
        }
        file.read_exact(&mut bytes[..take]).await?;
        left -= take as u64;
        stream
            .send_data(Bytes::copy_from_slice(&bytes[..take]), left == 0)
            .map_err(h2_error)?;
    }
    Ok(())
}

fn header_str<'a>(headers: &'a http::HeaderMap, name: &'static str) -> Result<&'a str> {
    let mut values = headers.get_all(name).iter();
    let value = values
        .next()
        .and_then(|v| v.to_str().ok())
        .ok_or_else(|| invalid("missing or invalid native HTTP/2 header"))?;
    if values.next().is_some() {
        return Err(invalid("duplicate native HTTP/2 header"));
    }
    Ok(value)
}

fn content_length(headers: &http::HeaderMap, max: u64) -> Result<u64> {
    let length = header_str(headers, "content-length")?
        .parse::<u64>()
        .map_err(|_| invalid("invalid native Content-Length"))?;
    if length == 0 || length > max {
        return Err(invalid("native peer transfer size bound"));
    }
    Ok(length)
}

async fn read_query(request: Request<h2::RecvStream>) -> Result<(RefName, Option<Id>)> {
    if header_str(request.headers(), "content-type")? != CONTROL {
        return Err(invalid("invalid native peer control type"));
    }
    let length = content_length(request.headers(), MAX_CONTROL as u64)? as usize;
    let mut stream = request.into_body();
    let mut body = Vec::with_capacity(length);
    while let Some(chunk) = timeout(IO_WAIT, stream.data()).await? {
        let chunk = chunk.map_err(h2_error)?;
        if chunk.len() > length - body.len() {
            return Err(invalid("surplus native control bytes"));
        }
        body.extend_from_slice(&chunk);
        stream
            .flow_control()
            .release_capacity(chunk.len())
            .map_err(h2_error)?;
    }
    if body.len() != length
        || timeout(IO_WAIT, stream.trailers())
            .await?
            .map_err(h2_error)?
            .is_some()
    {
        return Err(invalid("incomplete native control request"));
    }
    let query: HistoryQuery =
        serde_json::from_slice(&body).map_err(|_| invalid("invalid native history query"))?;
    let name = query.name.parse()?;
    let revision = query
        .revision
        .map(|value| value.parse::<Id>())
        .transpose()?;
    if revision.is_some_and(|id| id.kind != crate::REVISION_KIND) {
        return Err(invalid("native history query requires a revision ID"));
    }
    Ok((name, revision))
}
