//! One-repository authenticated native sync. No peer-supplied paths.
use super::super::{
    lifecycle::{LifecycleAction, LifecycleRequest},
    publication::{Outcome, Publication},
};
use super::*;
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use bytes::Bytes;
use http::{Method, Request, Response, StatusCode, Uri, header};
use rustls::{
    ClientConfig, RootCertStore, ServerConfig,
    pki_types::{CertificateDer, PrivateKeyDer, ServerName, pem::PemObject},
    server::WebPkiClientVerifier,
};
use serde::{Deserialize, Serialize};
use std::{
    future::poll_fn,
    net::SocketAddr,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    runtime::Runtime,
    sync::{OwnedSemaphorePermit, Semaphore},
    time::timeout,
};
use tokio_rustls::{TlsAcceptor, TlsConnector};

const ROUTE: &str = "/v1/history";
const LARGE_ROUTE: &str = "/v1/history-large";
const ANCESTOR: &str = "/v1/history-ancestor";
const LARGE_ANCESTOR: &str = "/v1/history-large-ancestor";
const REF: &str = "/v1/ref";
const REFS: &str = "/v1/refs";
const REF_STATE: &str = "/v1/ref-state";
const REF_LIFECYCLE: &str = "/v1/ref-lifecycle";
const MAX_REF_PAGE: usize = 32;
const PUSH: &str = "/v1/publish";
const STATUS: &str = "/v1/publication";
const CONTROL: &str = "application/json";
const HISTORY: &str = "application/octet-stream";
const LARGE_HISTORY: &str = "application/vnd.avc.history.v4";
const LARGE_CUSTODY: &str = "application/vnd.avc.custody.v4+json";
const LARGE_HAVE: &str = "avc-large-have";
const LARGE_DELTA_OFFER: &str = "avc-large-delta";
const LARGE_DELTA: &str = "application/vnd.avc.history-delta.v2";
const PUBLISH_LARGE_DELTA: &str = "avc-publish-large-delta";
const PUBLISH_LARGE_HISTORY: &str = "avc-publish-history-v4";
const DELTA: &str = "application/vnd.avc.history-delta.v1";
const PUBLISH_DELTA: &str = "avc-publish-delta";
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
struct ClientIdentity {
    ca: PathBuf,
    certificate: PathBuf,
    key: PathBuf,
    #[serde(default)]
    large_blob_history: bool,
}

fn archive_format(large_blob_history: bool) -> Result<Format> {
    let format = if large_blob_history {
        Format::LargeHistory
    } else {
        Format::History
    };
    format.require_supported()?;
    Ok(format)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ServiceConfig {
    listen: SocketAddr,
    tls: Identity,
    #[serde(default)]
    large_blob_history: bool,
    #[serde(default)]
    readers: Vec<PathBuf>,
    #[serde(default)]
    writers: Vec<PathBuf>,
    #[serde(default)]
    maintainers: Vec<PathBuf>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct HistoryQuery {
    name: String,
    revision: Option<String>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct AncestorQuery {
    name: String,
    tip: LeaseWire,
    ancestor: Option<String>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct LeaseWire {
    revision: String,
    generation: u64,
}

impl From<RefValue> for LeaseWire {
    fn from(value: RefValue) -> Self {
        Self {
            revision: value.revision.to_string(),
            generation: value.generation,
        }
    }
}

impl TryFrom<LeaseWire> for RefValue {
    type Error = Error;
    fn try_from(value: LeaseWire) -> Result<Self> {
        let revision = value.revision.parse::<Id>()?;
        let value = Self {
            revision,
            generation: value.generation,
        };
        check_lease(value)?;
        Ok(value)
    }
}

fn check_lease(value: RefValue) -> Result<()> {
    if value.revision.kind != crate::REVISION_KIND
        || value.generation == 0
        || value.generation > i64::MAX as u64
    {
        return Err(invalid("invalid native peer lease"));
    }
    Ok(())
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct VerifiedTip {
    store: String,
    name: String,
    tip: LeaseWire,
    custody_v1: String,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct RefReply {
    store: String,
    tip: Option<LeaseWire>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct RefStateQuery {
    store: Option<String>,
    name: String,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct LifecycleQuery {
    store: String,
    name: String,
    action: LifecycleAction,
    expected: LeaseWire,
    key: String,
}

#[derive(Deserialize, Serialize)]
#[serde(
    deny_unknown_fields,
    tag = "state",
    content = "tip",
    rename_all = "kebab-case"
)]
enum StateWire {
    Absent,
    Live(LeaseWire),
    Retired(LeaseWire),
}

impl From<RefState> for StateWire {
    fn from(state: RefState) -> Self {
        match state {
            RefState::Absent => Self::Absent,
            RefState::Live(tip) => Self::Live(tip.into()),
            RefState::Retired(tip) => Self::Retired(tip.into()),
        }
    }
}

impl TryFrom<StateWire> for RefState {
    type Error = Error;
    fn try_from(wire: StateWire) -> Result<Self> {
        Ok(match wire {
            StateWire::Absent => Self::Absent,
            StateWire::Live(tip) => Self::Live(tip.try_into()?),
            StateWire::Retired(tip) => Self::Retired(tip.try_into()?),
        })
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct RefStateReply {
    store: String,
    name: String,
    state: StateWire,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct RefListQuery {
    store: Option<String>,
    after: Option<String>,
    limit: usize,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct NamedRefWire {
    name: String,
    tip: LeaseWire,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct RefListReply {
    store: String,
    refs: Vec<NamedRefWire>,
    more: bool,
}

/// A single metadata snapshot of published names on the authenticated store.
/// Another page may see different refs. This does not verify object availability.
pub struct NativeRefPage {
    pub store: String,
    pub refs: Vec<NamedRef>,
    pub more: bool,
}

fn check_page_limit(limit: usize) -> Result<()> {
    if !(1..=MAX_REF_PAGE).contains(&limit) {
        return Err(invalid("native peer reference page limit must be 1..=32"));
    }
    Ok(())
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct StatusQuery {
    store: String,
    key: String,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct PublishQuery {
    store: String,
    key: String,
    name: String,
    revision: String,
    expected: Option<LeaseWire>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields, tag = "outcome", rename_all = "kebab-case")]
enum ResultWire {
    Published {
        name: String,
        before: Option<LeaseWire>,
        after: LeaseWire,
    },
    Stale {
        name: String,
        observed: Option<LeaseWire>,
    },
    Retired {
        name: String,
        observed: LeaseWire,
    },
    NotRecorded,
}

impl From<Option<Outcome>> for ResultWire {
    fn from(outcome: Option<Outcome>) -> Self {
        match outcome {
            Some(Outcome::Published(r)) => Self::Published {
                name: r.name.as_str().into(),
                before: r.before.map(Into::into),
                after: r.after.into(),
            },
            Some(Outcome::Stale {
                name,
                observed: RefState::Retired(value),
            }) => Self::Retired {
                name: name.as_str().into(),
                observed: value.into(),
            },
            Some(Outcome::Stale { name, observed }) => Self::Stale {
                name: name.as_str().into(),
                observed: observed.value().map(Into::into),
            },
            None => Self::NotRecorded,
        }
    }
}

/// A checked outcome returned by the authenticated peer.
#[derive(Debug)]
pub enum NativePublication {
    Published(RefReceipt),
    Stale {
        name: RefName,
        observed: Option<RefValue>,
    },
    Retired {
        name: RefName,
        observed: RefValue,
    },
    NotRecorded,
}

impl ResultWire {
    fn decode(self, key: &str) -> Result<NativePublication> {
        Ok(match self {
            Self::Published {
                name,
                before,
                after,
            } => {
                let before: Option<RefValue> = before.map(TryInto::try_into).transpose()?;
                let after: RefValue = after.try_into()?;
                if before.map_or(0, |v| v.generation).checked_add(1) != Some(after.generation) {
                    return Err(invalid("invalid native publication generation"));
                }
                NativePublication::Published(RefReceipt {
                    request_key: key.into(),
                    name: name.parse()?,
                    before,
                    after,
                    operation: RefOperation::SyncHistory {
                        revision: after.revision,
                    },
                })
            }
            Self::Stale { name, observed } => NativePublication::Stale {
                name: name.parse()?,
                observed: observed.map(TryInto::try_into).transpose()?,
            },
            Self::Retired { name, observed } => NativePublication::Retired {
                name: name.parse()?,
                observed: observed.try_into()?,
            },
            Self::NotRecorded => NativePublication::NotRecorded,
        })
    }
}

fn encode(value: &impl Serialize) -> Result<Vec<u8>> {
    let bytes =
        serde_json::to_vec(value).map_err(|_| invalid("invalid native peer control data"))?;
    if bytes.len() > MAX_CONTROL {
        return Err(invalid("native peer control size bound"));
    }
    Ok(bytes)
}

fn parse<T: serde::de::DeserializeOwned>(bytes: &[u8]) -> Result<T> {
    serde_json::from_slice(bytes).map_err(|_| invalid("invalid native peer control data"))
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
    store: String,
}

fn instance(repo: &Repository) -> Result<String> {
    Ok(repo.connection.query_row(
        "SELECT lower(hex(instance)) FROM repository WHERE singleton = 1",
        [],
        |r| r.get(0),
    )?)
}

fn check_store(store: &str) -> Result<()> {
    if store.len() != 32
        || !store
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return Err(invalid(
            "native store ID must be 32 lowercase hexadecimal digits",
        ));
    }
    Ok(())
}

impl ProjectPin {
    fn new(project: &Path) -> Result<Self> {
        let project = project.canonicalize()?;
        let database = Endpoints::identity(&project)?;
        let store = instance(&Repository::open_for_inspection(&project)?)?;
        let pin = Self {
            project,
            database,
            store,
        };
        pin.check()?;
        Ok(pin)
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
        if instance(&repo)? != self.store {
            return Err(invalid("native store instance changed"));
        }
        Ok(repo)
    }
}

mod client;
mod server;

mod binding;
pub use binding::NativePeerBinding;
pub use client::{NativeFetchTarget, PullHistory, TlsPeer};
pub use server::serve_native;

async fn receive_file(mut stream: h2::RecvStream, length: u64) -> Result<File> {
    let mut file = tokio::fs::File::from_std(tempfile::tempfile()?);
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
    Ok(file)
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

async fn read_json<T: serde::de::DeserializeOwned>(
    headers: &http::HeaderMap,
    stream: h2::RecvStream,
) -> Result<T> {
    read_json_as(headers, stream, CONTROL).await
}

async fn read_json_as<T: serde::de::DeserializeOwned>(
    headers: &http::HeaderMap,
    mut stream: h2::RecvStream,
    content_type: &str,
) -> Result<T> {
    if header_str(headers, "content-type")? != content_type {
        return Err(invalid("invalid native peer control type"));
    }
    let length = content_length(headers, MAX_CONTROL as u64)? as usize;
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
    parse(&body)
}

async fn read_query(request: Request<h2::RecvStream>) -> Result<(RefName, Option<Id>)> {
    let (parts, stream) = request.into_parts();
    let query: HistoryQuery = read_json(&parts.headers, stream).await?;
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
