//! The control plane of a running server, as the command line talks to it: the requests the
//! client subcommands make, and the client the terminal console reads everything through.

use std::collections::VecDeque;
use std::fmt;
use std::time::Duration;

use reqwest::header::CONTENT_LENGTH;
use reqwest::{Client, Method, RequestBuilder, StatusCode};
use serde::de::DeserializeOwned;
use x_disk_spec::{
    ApiError, AuthStatusResponse, CredentialEvent, DriverSchemaDescriptor, DriverSchemasResponse,
    HealthResponse, ListEntriesResponse, LocalMountStatus, MetricsSnapshot, MountConfigSnapshot,
    MountInfo, ProxyListResponse, ProxyProtocol, ProxySummary, PutSecretResponse,
    SecretListResponse, StartLocalMountRequest,
};

use crate::ClientOpts;

/// How long the first request waits to learn whether a server listens at the address.
const PROBE: Duration = Duration::from_secs(3);

/// How long an ordinary request waits. Each of them is answered from the server's own state or
/// from its metadata cache.
const ORDINARY: Duration = Duration::from_secs(10);

/// How long a request waits that has to wait for the host the server runs on. Whether the host
/// can mount is found out by trying to load FUSE, and a host that cannot takes a while to say so.
const PATIENT: Duration = Duration::from_secs(30);

/// The server's answer to a request it did not take as asked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Refused {
    /// The status the server answered with.
    pub(crate) status: StatusCode,
    /// The code the server gave, when its answer was an `ApiError`.
    pub(crate) code: Option<String>,
    /// What the server said, or its whole answer when it was not an `ApiError`.
    pub(crate) message: String,
}

impl std::error::Error for Refused {}

impl fmt::Display for Refused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "server returned HTTP {}{}", self.status, self.stated())
    }
}

impl Refused {
    fn new(status: StatusCode, body: &str) -> Self {
        match serde_json::from_str::<ApiError>(body) {
            Ok(err) => Self {
                status,
                code: Some(err.code),
                message: err.message,
            },
            Err(_) => Self {
                status,
                code: None,
                message: body.trim().to_string(),
            },
        }
    }

    /// Whether the gateway's own check turned the request away (`vfs-semantics.md`, section 9).
    /// The caller has to present the gateway's token; no drive has to be authorized again.
    pub(crate) fn is_unauthorized(&self) -> bool {
        self.status == StatusCode::UNAUTHORIZED
    }

    /// What stands after the status: the code and the message, the answer as it came, or nothing.
    fn stated(&self) -> String {
        match &self.code {
            Some(code) => format!(" [{code}]: {}", self.message),
            None if self.message.is_empty() => String::new(),
            None => format!(": {}", self.message),
        }
    }
}

/// Why a request to the server did not come back as asked.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub(crate) enum ClientError {
    /// The server could not be reached.
    #[error("failed to connect to x-disk server: {0}")]
    Connect(String),
    /// The server's answer broke off before it is complete.
    #[error("failed to read server response: {0}")]
    Read(String),
    /// The server answered, but not with a status the caller was waiting for.
    #[error(transparent)]
    Refused(#[from] Refused),
    /// The answer has the status the caller waited for, but does not say what it should.
    #[error("invalid JSON from server: {0}")]
    Decode(String),
}

impl ClientError {
    /// Whether the gateway turned the request away for want of its token.
    pub(crate) fn is_unauthorized(&self) -> bool {
        matches!(self, Self::Refused(refused) if refused.is_unauthorized())
    }
}

/// The HTTP library's account of a failed request and of each error behind it, without the
/// address of the request, which names the server the way the user wrote it.
pub(crate) fn request_failure(err: reqwest::Error) -> String {
    let err = err.without_url();
    let mut text = String::new();
    let mut cause: Option<&(dyn std::error::Error + 'static)> = Some(&err);
    while let Some(current) = cause {
        if !text.is_empty() {
            text.push_str(": ");
        }
        text.push_str(&current.to_string());
        cause = current.source();
    }
    text
}

pub(crate) fn build_request(
    http: &Client,
    client: &ClientOpts,
    method: Method,
    path_and_query: &str,
) -> RequestBuilder {
    let base = client.server.trim_end_matches('/');
    let url = format!("{base}{path_and_query}");
    let req = http.request(method, url);
    if let Some(tok) = client.token.as_deref().filter(|t| !t.trim().is_empty()) {
        req.bearer_auth(tok)
    } else {
        req
    }
}

/// `text` as one segment of the path of a request. What is not a letter, a digit or one of
/// `-._~` is written as the bytes of its UTF-8, each behind a percent sign, so that a key
/// with a space, a `?` or Chinese in it reaches the server as it was written.
pub(crate) fn segment(text: &str) -> String {
    let mut said = String::new();
    for byte in text.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                said.push(byte as char)
            }
            _ => said.push_str(&format!("%{byte:02X}")),
        }
    }
    said
}

/// Where `vfs_path` is under the server's WebDAV gateway: each segment as `segment` writes
/// it, so that a name with a space, a `+`, a `%`, a `?` or Chinese in it reaches the gateway
/// as it was written (`vfs-semantics.md`, section 3).
pub(crate) fn dav_path(vfs_path: &str) -> String {
    let segments: Vec<String> = vfs_path
        .split('/')
        .filter(|segment| !segment.is_empty())
        .map(segment)
        .collect();
    format!("/dav/{}", segments.join("/"))
}

/// The method of a WebDAV request, which the HTTP library has no name for.
fn method(named: &[u8]) -> Method {
    Method::from_bytes(named).expect("a WebDAV method is spelled the way RFC 4918 does")
}

/// Sends `req` and returns the server's answer when its status is one of `expected`.
async fn answer(req: RequestBuilder, expected: &[StatusCode]) -> Result<String, ClientError> {
    let resp = req
        .send()
        .await
        .map_err(|e| ClientError::Connect(request_failure(e)))?;
    let status = resp.status();
    let body = resp
        .text()
        .await
        .map_err(|e| ClientError::Read(request_failure(e)))?;
    if !expected.contains(&status) {
        return Err(Refused::new(status, &body).into());
    }
    Ok(body)
}

async fn read_json<T: DeserializeOwned>(
    req: RequestBuilder,
    expected: &[StatusCode],
) -> Result<T, ClientError> {
    let body = answer(req, expected).await?;
    serde_json::from_str(&body).map_err(|e| ClientError::Decode(e.to_string()))
}

pub(crate) async fn send_json<T: DeserializeOwned>(
    req: RequestBuilder,
    expected: &[StatusCode],
) -> Result<T, String> {
    read_json(req, expected).await.map_err(|e| e.to_string())
}

pub(crate) async fn send_empty(req: RequestBuilder, expected: &[StatusCode]) -> Result<(), String> {
    answer(req, expected)
        .await
        .map(|_| ())
        .map_err(|e| e.to_string())
}

/// How long a request may take before the console gives up on it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Wait {
    Probe,
    Ordinary,
    /// One that waits for the host the server runs on.
    Patient,
    /// A stream: it lasts as long as the server keeps going.
    Endless,
}

impl Wait {
    fn limit(self) -> Option<Duration> {
        match self {
            Self::Probe => Some(PROBE),
            Self::Ordinary => Some(ORDINARY),
            Self::Patient => Some(PATIENT),
            Self::Endless => None,
        }
    }
}

/// A mount as a client sends it: where it goes, and the drive's configuration with its
/// credentials in the clear, the way the server keeps them encrypted.
#[derive(Debug, Clone)]
pub(crate) struct MountSpec<'a> {
    pub(crate) mount_path: &'a str,
    pub(crate) driver_id: Option<&'a str>,
    pub(crate) proxy_id: Option<&'a str>,
    pub(crate) config: serde_json::Value,
}

impl MountSpec<'_> {
    fn body(&self) -> serde_json::Value {
        serde_json::json!({
            "mount_path": self.mount_path,
            "driver_id": self.driver_id,
            "proxy_id": self.proxy_id,
            "config": self.config,
        })
    }
}

/// A proxy as a client sends it, the way `PutProxyRequest` reads it: with the password in
/// the clear, the way the server keeps it encrypted.
///
/// It is not `PutProxyRequest` itself, serialized: a `SecretString` says `[REDACTED]` where
/// its value would go, and the server would keep that for the password.
#[derive(Clone)]
pub(crate) struct ProxySpec<'a> {
    pub(crate) name: &'a str,
    pub(crate) protocol: ProxyProtocol,
    pub(crate) host: &'a str,
    pub(crate) port: u16,
    pub(crate) username: Option<&'a str>,
    pub(crate) password: Option<&'a str>,
    pub(crate) keep_existing_password: bool,
    pub(crate) no_proxy: Option<&'a str>,
    pub(crate) description: Option<&'a str>,
}

impl ProxySpec<'_> {
    fn body(&self) -> serde_json::Value {
        serde_json::json!({
            "name": self.name,
            "protocol": self.protocol,
            "host": self.host,
            "port": self.port,
            "username": self.username,
            "password": self.password,
            "keep_existing_password": self.keep_existing_password,
            "no_proxy": self.no_proxy,
            "description": self.description,
        })
    }
}

// Said without the password.
impl fmt::Debug for ProxySpec<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProxySpec")
            .field("name", &self.name)
            .field("protocol", &self.protocol)
            .field("host", &self.host)
            .field("port", &self.port)
            .field("username", &self.username)
            .field("password", &self.password.as_ref().map(|_| "[REDACTED]"))
            .field("keep_existing_password", &self.keep_existing_password)
            .field("no_proxy", &self.no_proxy)
            .field("description", &self.description)
            .finish()
    }
}

/// The control plane of the server at the address and with the token of a `ClientOpts`.
pub(crate) struct ApiClient {
    opts: ClientOpts,
    http: Client,
}

impl ApiClient {
    pub(crate) fn new(opts: &ClientOpts) -> Self {
        Self {
            opts: opts.clone(),
            http: Client::new(),
        }
    }

    fn call(&self, method: Method, path_and_query: &str, wait: Wait) -> RequestBuilder {
        let request = build_request(&self.http, &self.opts, method, path_and_query);
        match wait.limit() {
            Some(limit) => request.timeout(limit),
            None => request,
        }
    }

    /// Whether a server is at the address, and whether it takes the token.
    pub(crate) async fn auth_status(&self) -> Result<AuthStatusResponse, ClientError> {
        read_json(
            self.call(Method::GET, "/api/v1/auth/status", Wait::Probe),
            &[StatusCode::OK],
        )
        .await
    }

    pub(crate) async fn health(&self) -> Result<HealthResponse, ClientError> {
        read_json(
            self.call(Method::GET, "/api/v1/health", Wait::Ordinary),
            &[StatusCode::OK],
        )
        .await
    }

    pub(crate) async fn mounts(&self) -> Result<Vec<MountInfo>, ClientError> {
        read_json(
            self.call(Method::GET, "/api/v1/mounts", Wait::Ordinary),
            &[StatusCode::OK],
        )
        .await
    }

    /// The server looks into whether its host can mount before it answers, and can take a
    /// while about it.
    pub(crate) async fn local_mount(&self) -> Result<LocalMountStatus, ClientError> {
        read_json(
            self.call(Method::GET, "/api/v1/local-mount", Wait::Patient),
            &[StatusCode::OK],
        )
        .await
    }

    /// The console gives up on a mount after a while; the command line waits as long as it
    /// always did.
    pub(crate) async fn create_mount(
        &self,
        mount: &MountSpec<'_>,
        wait: Wait,
    ) -> Result<MountInfo, ClientError> {
        let request = self
            .call(Method::POST, "/api/v1/mounts", wait)
            .json(&mount.body());
        read_json(request, &[StatusCode::CREATED]).await
    }

    /// The drives the server can build, with what each of them asks for.
    pub(crate) async fn driver_schemas(&self) -> Result<Vec<DriverSchemaDescriptor>, ClientError> {
        let listed: DriverSchemasResponse = read_json(
            self.call(Method::GET, "/api/v1/drivers/schemas", Wait::Ordinary),
            &[StatusCode::OK],
        )
        .await?;
        Ok(listed.drivers)
    }

    /// A mount's configuration as the server kept it, without the credentials it was given
    /// in the clear (`vfs-semantics.md`, section 7).
    pub(crate) async fn mount_config(
        &self,
        mount_path: &str,
    ) -> Result<MountConfigSnapshot, ClientError> {
        let request = self
            .call(Method::GET, "/api/v1/mounts/config", Wait::Ordinary)
            .query(&[("path", mount_path)]);
        read_json(request, &[StatusCode::OK]).await
    }

    /// Changes a mount that is there; a secret field left empty keeps what the server has.
    pub(crate) async fn update_mount(
        &self,
        mount: &MountSpec<'_>,
        wait: Wait,
    ) -> Result<MountInfo, ClientError> {
        let request = self
            .call(Method::PUT, "/api/v1/mounts", wait)
            .json(&mount.body());
        read_json(request, &[StatusCode::OK]).await
    }

    pub(crate) async fn delete_mount(&self, mount_path: &str) -> Result<(), ClientError> {
        let request = self
            .call(Method::DELETE, "/api/v1/mounts", Wait::Ordinary)
            .query(&[("path", mount_path)]);
        answer(request, &[StatusCode::NO_CONTENT]).await.map(|_| ())
    }

    /// The keys of the secrets the server keeps. Their values are never sent.
    pub(crate) async fn secrets(&self) -> Result<SecretListResponse, ClientError> {
        read_json(
            self.call(Method::GET, "/api/v1/secrets", Wait::Ordinary),
            &[StatusCode::OK],
        )
        .await
    }

    /// Saves the secret `key`: the server keeps `value` encrypted, and builds again every
    /// mount that takes a credential from it, unless its drive refuses. That can mean asking a
    /// drive, so it is not hurried. The value goes into the body as it is: `PutSecretRequest`
    /// serialized would say `[REDACTED]` in its place, and the server would keep that.
    pub(crate) async fn put_secret(
        &self,
        key: &str,
        value: &str,
        description: Option<&str>,
    ) -> Result<PutSecretResponse, ClientError> {
        let request = self
            .call(
                Method::PUT,
                &format!("/api/v1/secrets/{}", segment(key)),
                Wait::Patient,
            )
            .json(&serde_json::json!({
                "value": value,
                "description": description,
            }));
        read_json(request, &[StatusCode::OK]).await
    }

    pub(crate) async fn delete_secret(&self, key: &str) -> Result<(), ClientError> {
        let request = self.call(
            Method::DELETE,
            &format!("/api/v1/secrets/{}", segment(key)),
            Wait::Ordinary,
        );
        answer(request, &[StatusCode::NO_CONTENT]).await.map(|_| ())
    }

    /// The proxies the server keeps. Their passwords are never sent: each says only whether
    /// it has one.
    pub(crate) async fn proxies(&self) -> Result<ProxyListResponse, ClientError> {
        read_json(
            self.call(Method::GET, "/api/v1/proxies", Wait::Ordinary),
            &[StatusCode::OK],
        )
        .await
    }

    /// Saves the proxy `id`. A password given takes the place of the one the server has;
    /// without one, the server keeps it only where asked to.
    pub(crate) async fn put_proxy(
        &self,
        id: &str,
        proxy: &ProxySpec<'_>,
    ) -> Result<ProxySummary, ClientError> {
        let request = self
            .call(
                Method::PUT,
                &format!("/api/v1/proxies/{}", segment(id)),
                Wait::Ordinary,
            )
            .json(&proxy.body());
        read_json(request, &[StatusCode::OK]).await
    }

    pub(crate) async fn delete_proxy(&self, id: &str) -> Result<(), ClientError> {
        let request = self.call(
            Method::DELETE,
            &format!("/api/v1/proxies/{}", segment(id)),
            Wait::Ordinary,
        );
        answer(request, &[StatusCode::NO_CONTENT]).await.map(|_| ())
    }

    /// Mounts the server's namespace on a directory of its host. The host can take a while
    /// to mount.
    pub(crate) async fn start_local_mount(
        &self,
        request: &StartLocalMountRequest,
    ) -> Result<LocalMountStatus, ClientError> {
        let request = self
            .call(Method::POST, "/api/v1/local-mount", Wait::Patient)
            .json(request);
        read_json(request, &[StatusCode::OK]).await
    }

    pub(crate) async fn stop_local_mount(&self) -> Result<LocalMountStatus, ClientError> {
        read_json(
            self.call(Method::DELETE, "/api/v1/local-mount", Wait::Patient),
            &[StatusCode::OK],
        )
        .await
    }

    /// What is in the directory at `path` (`vfs-semantics.md`, section 8): what the server
    /// has read before, unless `refresh` has it ask the drive again.
    pub(crate) async fn list(
        &self,
        path: &str,
        refresh: bool,
    ) -> Result<ListEntriesResponse, ClientError> {
        let refresh = refresh.to_string();
        read_json(
            self.call(Method::GET, "/api/v1/fs/list", Wait::Ordinary)
                .query(&[("path", path), ("refresh", refresh.as_str())]),
            &[StatusCode::OK],
        )
        .await
    }

    /// Whether something is at `path` on the drive. The drive is asked, and not what the
    /// server has read before (`vfs-semantics.md`, section 8): what came to the drive by
    /// another way since its directory was read is known to the drive alone. It is not
    /// hurried: the drive may be far away.
    pub(crate) async fn is_there(&self, path: &str) -> Result<bool, ClientError> {
        let resp = self
            .call(Method::GET, "/api/v1/fs/stat", Wait::Patient)
            .query(&[("path", path), ("refresh", "true")])
            .send()
            .await
            .map_err(|e| ClientError::Connect(request_failure(e)))?;
        let status = resp.status();
        if status == StatusCode::NOT_FOUND {
            return Ok(false);
        }
        let body = resp
            .text()
            .await
            .map_err(|e| ClientError::Read(request_failure(e)))?;
        if status != StatusCode::OK {
            return Err(Refused::new(status, &body).into());
        }
        Ok(true)
    }

    /// Makes the directory at `path`. It is not hurried: the drive may be far away.
    pub(crate) async fn make_directory(&self, path: &str) -> Result<(), ClientError> {
        answer(
            self.call(method(b"MKCOL"), &dav_path(path), Wait::Patient),
            &[StatusCode::CREATED],
        )
        .await
        .map(|_| ())
    }

    /// Takes away the file or the directory at `path`, and with a directory everything in it.
    pub(crate) async fn delete_entry(&self, path: &str) -> Result<(), ClientError> {
        answer(
            self.call(Method::DELETE, &dav_path(path), Wait::Patient),
            &[StatusCode::NO_CONTENT],
        )
        .await
        .map(|_| ())
    }

    /// Gives the file or directory at `from` the place `to`. Nothing there is written over:
    /// where something is at `to` already, the gateway answers `412` (`vfs-semantics.md`,
    /// section 3).
    pub(crate) async fn move_entry(&self, from: &str, to: &str) -> Result<(), ClientError> {
        self.relocated(method(b"MOVE"), from, to).await
    }

    /// Copies the file or directory at `from` to `to`. Nothing there is written over.
    pub(crate) async fn copy_entry(&self, from: &str, to: &str) -> Result<(), ClientError> {
        self.relocated(method(b"COPY"), from, to).await
    }

    async fn relocated(&self, method: Method, from: &str, to: &str) -> Result<(), ClientError> {
        answer(
            self.call(method, &dav_path(from), Wait::Patient)
                .header("Destination", dav_path(to))
                .header("Overwrite", "F"),
            &[StatusCode::CREATED],
        )
        .await
        .map(|_| ())
    }

    /// The request that writes `body` to the file at `path`, whole. With `size` the gateway is
    /// told how much is coming, which a drive that writes in parts needs to know.
    pub(crate) fn upload(
        &self,
        path: &str,
        size: Option<u64>,
        body: reqwest::Body,
    ) -> RequestBuilder {
        let request = self
            .call(Method::PUT, &dav_path(path), Wait::Endless)
            .body(body);
        match size {
            Some(size) => request.header(CONTENT_LENGTH, size),
            None => request,
        }
    }

    /// Sends an upload and says whether the gateway took it, whole.
    pub(crate) async fn sent(&self, request: RequestBuilder) -> Result<(), ClientError> {
        answer(request, &[StatusCode::CREATED, StatusCode::NO_CONTENT])
            .await
            .map(|_| ())
    }

    /// Starts the download of the file at `path`: what comes back is read a block at a
    /// time. `proxy=1` keeps the reading at the gateway, which would otherwise answer with a
    /// direct link for a drive that has one (`vfs-semantics.md`, section 4).
    pub(crate) async fn started_download(
        &self,
        path: &str,
    ) -> Result<reqwest::Response, ClientError> {
        let response = self
            .call(
                Method::GET,
                &format!("{}?proxy=1", dav_path(path)),
                Wait::Endless,
            )
            .send()
            .await
            .map_err(|err| ClientError::Connect(request_failure(err)))?;
        let status = response.status();
        if status != StatusCode::OK {
            let body = response.text().await.unwrap_or_default();
            return Err(Refused::new(status, &body).into());
        }
        Ok(response)
    }

    /// Opens the metrics stream of the server.
    pub(crate) async fn metrics_stream(&self) -> Result<MetricsStream, ClientError> {
        let response = self
            .call(Method::GET, "/api/v1/metrics/stream", Wait::Endless)
            .send()
            .await
            .map_err(|e| ClientError::Connect(request_failure(e)))?;
        let status = response.status();
        if status != StatusCode::OK {
            let body = response.text().await.unwrap_or_default();
            return Err(Refused::new(status, &body).into());
        }
        Ok(MetricsStream {
            response,
            framing: SseParser::default(),
            events: VecDeque::new(),
        })
    }
}

/// One event of the metrics stream: a snapshot, or what became of a mount's credentials.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum StreamEvent {
    Metrics(MetricsSnapshot),
    Credential(CredentialEvent),
}

/// The metrics stream of a running server, read one event at a time.
pub(crate) struct MetricsStream {
    response: reqwest::Response,
    framing: SseParser,
    events: VecDeque<StreamEvent>,
}

impl MetricsStream {
    /// The next event, or `None` once the server has closed the stream.
    pub(crate) async fn next_event(&mut self) -> Result<Option<StreamEvent>, ClientError> {
        loop {
            if let Some(event) = self.events.pop_front() {
                return Ok(Some(event));
            }
            match self.response.chunk().await {
                Ok(Some(bytes)) => {
                    self.events.extend(
                        self.framing
                            .push(&bytes)
                            .into_iter()
                            .filter_map(stream_event),
                    );
                }
                Ok(None) => return Ok(None),
                Err(err) => return Err(ClientError::Read(request_failure(err))),
            }
        }
    }
}

/// What an event of the metrics stream says, when it is one the console listens for.
fn stream_event(sse: Sse) -> Option<StreamEvent> {
    match sse.event.as_deref() {
        Some("metrics") => serde_json::from_str(&sse.data)
            .ok()
            .map(StreamEvent::Metrics),
        Some("credential") => serde_json::from_str(&sse.data)
            .ok()
            .map(StreamEvent::Credential),
        _ => None,
    }
}

/// An event of a `text/event-stream` body, as the framing leaves it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Sse {
    pub(crate) event: Option<String>,
    pub(crate) data: String,
}

/// Reads a `text/event-stream` body as its bytes arrive. The framing does not care where a
/// chunk ends, so neither does this.
#[derive(Debug, Default)]
pub(crate) struct SseParser {
    unread: Vec<u8>,
    event: Option<String>,
    data: Vec<String>,
}

impl SseParser {
    /// Takes the next bytes and gives back every event they completed.
    pub(crate) fn push(&mut self, bytes: &[u8]) -> Vec<Sse> {
        self.unread.extend_from_slice(bytes);
        let mut events = Vec::new();
        while let Some((end, through)) = next_line(&self.unread) {
            let mut line: Vec<u8> = self.unread.drain(..through).collect();
            line.truncate(end);
            self.take(&line, &mut events);
        }
        events
    }

    fn take(&mut self, line: &[u8], events: &mut Vec<Sse>) {
        if line.is_empty() {
            if !self.data.is_empty() {
                events.push(Sse {
                    event: self.event.take(),
                    data: self.data.join("\n"),
                });
            }
            self.data.clear();
            self.event = None;
            return;
        }
        // A comment: the keep-alive the server sends between snapshots.
        if line[0] == b':' {
            return;
        }
        let line = String::from_utf8_lossy(line);
        let (field, value) = line.split_once(':').unwrap_or((&line, ""));
        let value = value.strip_prefix(' ').unwrap_or(value);
        match field {
            "event" => self.event = Some(value.to_string()),
            "data" => self.data.push(value.to_string()),
            _ => {}
        }
    }
}

/// Where the first line of `bytes` ends and where what follows it starts, or `None` while the
/// line may still go on.
fn next_line(bytes: &[u8]) -> Option<(usize, usize)> {
    let end = bytes.iter().position(|&b| b == b'\r' || b == b'\n')?;
    // A carriage return at the very end may be the first half of a CRLF.
    if bytes[end] == b'\r' && end + 1 == bytes.len() {
        return None;
    }
    let through = if bytes[end] == b'\r' && bytes.get(end + 1) == Some(&b'\n') {
        end + 2
    } else {
        end + 1
    };
    Some((end, through))
}

/// A server for the tests, wherever in this crate they are.
#[cfg(test)]
pub(crate) mod testing {
    use std::sync::Arc;

    use x_disk_api::{api_router, ApiState, SystemMonitor};
    use x_disk_core::{
        derive_master_key, GatewayAuth, SecretStore, SqlSecretStore, VfsPath, VfsService,
    };
    use x_disk_drivers::{
        builtin_driver_schema_descriptors, create_memory_driver, BuiltinDriverFactory,
    };
    use x_disk_proto_webdav::{webdav_router, WebDavConfig};
    use x_disk_spec::{BuildInfo, SecretString};

    /// The gateway's token, which must never turn up in a log.
    pub(crate) const TOKEN: &str = "SENTINEL-7f3a-TOKEN";

    /// A server with a database and one drive, on a port of its own, and the store it keeps.
    pub(crate) async fn server() -> Served {
        let vfs = Arc::new(VfsService::new());
        vfs.mount(
            VfsPath::parse("/demo").unwrap(),
            create_memory_driver("demo-memory", false),
        )
        .unwrap();
        serving(vfs).await
    }

    /// A server as `server` is, with the drives of `vfs`.
    pub(crate) async fn serving(vfs: Arc<VfsService>) -> Served {
        let dir = tempfile::tempdir().unwrap();
        let url = format!("sqlite://{}?mode=rwc", dir.path().join("x.db").display());
        let store = Arc::new(
            SqlSecretStore::connect(&url, derive_master_key("one-time"))
                .await
                .unwrap(),
        );
        let state = ApiState {
            vfs: Arc::clone(&vfs),
            driver_schemas: builtin_driver_schema_descriptors(),
            driver_factory: Some(Arc::new(BuiltinDriverFactory)),
            secret_store: Some(Arc::clone(&store) as Arc<dyn SecretStore>),
            api_token: Some(SecretString::new(TOKEN)),
            local_mount: None,
            system: SystemMonitor::start(BuildInfo::default()),
        };
        // Its files are where `x-disk serve` has them: under `/dav`, behind the same token.
        let files = webdav_router(
            Arc::clone(&vfs),
            WebDavConfig {
                mount_prefix: "/dav".to_string(),
                allow_direct_link: false,
                auth: GatewayAuth::new(Some(SecretString::new(TOKEN))),
                read_only: false,
            },
        );
        let app = axum::Router::new()
            .merge(api_router(state))
            .nest_service("/dav", files);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Served {
            base,
            store,
            _dir: dir,
        }
    }

    pub(crate) struct Served {
        /// Where the server listens.
        pub(crate) base: String,
        pub(crate) store: Arc<SqlSecretStore>,
        pub(crate) _dir: tempfile::TempDir,
    }
}

#[cfg(test)]
mod tests {
    use x_disk_core::SecretStore;
    use x_disk_spec::{DatabaseKind, DriverConfig, EntryKind};

    use super::testing::{server, TOKEN};
    use super::*;

    /// A refusal is stated the way the command line always stated it, whichever shape the
    /// server's answer has.
    #[test]
    fn a_refusal_is_stated_with_its_code_its_message_or_nothing() {
        let stated = |status: StatusCode, body: &str| Refused::new(status, body).to_string();
        assert_eq!(
            stated(
                StatusCode::NOT_FOUND,
                r#"{"code":"VFS_NOT_FOUND","message":"mount point not found: /x","trace_id":null}"#
            ),
            "server returned HTTP 404 Not Found [VFS_NOT_FOUND]: mount point not found: /x"
        );
        assert_eq!(
            stated(StatusCode::BAD_GATEWAY, "   \n"),
            "server returned HTTP 502 Bad Gateway"
        );
        assert_eq!(
            stated(StatusCode::BAD_GATEWAY, "  the drive is away \n"),
            "server returned HTTP 502 Bad Gateway: the drive is away"
        );
    }

    const FIRST: &str = r#"{"timestamp_ms":1000,"active_mounts":1,"cache_entry_count":0,"resources":{"uptime_ms":1000,"memory_rss_bytes":1,"cpu_percent":0.0,"host_memory_used_bytes":1,"host_memory_total_bytes":2,"host_cpu_percent":0.0}}"#;
    const SECOND: &str = r#"{"timestamp_ms":6000,"active_mounts":1,"cache_entry_count":0,"resources":{"uptime_ms":6000,"memory_rss_bytes":1,"cpu_percent":0.0,"host_memory_used_bytes":1,"host_memory_total_bytes":2,"host_cpu_percent":0.0}}"#;

    /// The server's chunks end wherever they end, and a multi-byte character may straddle two
    /// of them: the events come out the same at every seam.
    #[test]
    fn a_stream_cut_anywhere_reads_the_same() {
        let text = format!(
            "event: credential\ndata: {{\"mount_path\":\"/中文\"}}\n\nevent: metrics\ndata: {FIRST}\n\nevent: metrics\ndata: {SECOND}\n\n"
        );
        let bytes = text.as_bytes();
        let whole = SseParser::default().push(bytes);
        assert_eq!(whole.len(), 3);
        for seam in 0..bytes.len() {
            let mut parser = SseParser::default();
            let mut events = parser.push(&bytes[..seam]);
            events.extend(parser.push(&bytes[seam..]));
            assert_eq!(events, whole, "cut at byte {seam}");
        }
    }

    /// Lines end the way the server ends them, with LF or with CRLF; a comment keeps the
    /// connection alive without saying anything; lines of data are joined by newlines; and
    /// whatever is still coming when the stream ends is not an event.
    #[test]
    fn comments_line_endings_and_split_data_are_read_as_written() {
        let mut parser = SseParser::default();
        let events = parser.push(
            b": keep-alive\r\nevent: metrics\r\ndata: {\"timestamp_ms\":\r\ndata: 7}\r\n\r\nretry: 3000\ndata: not listened for\n\n",
        );
        assert_eq!(
            events,
            vec![
                Sse {
                    event: Some("metrics".to_string()),
                    data: "{\"timestamp_ms\":\n7}".to_string()
                },
                Sse {
                    event: None,
                    data: "not listened for".to_string()
                }
            ]
        );
        assert!(SseParser::default()
            .push(b"event: metrics\ndata: {")
            .is_empty());
    }

    /// An answer that breaks off before it is complete is not mistaken for one the server
    /// refused to give, and does not name the address it came from.
    #[tokio::test]
    async fn an_answer_that_breaks_off_is_reported_as_unread() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let _ = socket.read(&mut [0u8; 1024]).await;
            // A body shorter than the length it announces, then the end of the connection.
            socket
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 400\r\n\r\n{\"status\"")
                .await
                .unwrap();
        });

        let opts = ClientOpts {
            server: format!("http://{addr}"),
            token: Some(TOKEN.to_string()),
        };
        let request = build_request(&Client::new(), &opts, Method::GET, "/api/v1/health");
        let error = read_json::<x_disk_spec::HealthResponse>(request, &[StatusCode::OK])
            .await
            .unwrap_err();
        assert!(matches!(error, ClientError::Read(_)), "{error}");
        assert!(
            error
                .to_string()
                .starts_with("failed to read server response: "),
            "{error}"
        );
        assert!(!error.to_string().contains("SENTINEL"), "{error}");
        assert!(!error.to_string().contains(&addr.to_string()), "{error}");
    }

    /// A mount goes up as the client writes it, with the credentials in the clear, and comes
    /// back as the server describes it. What the server refuses is told in the words the
    /// command line has always used.
    #[tokio::test]
    async fn a_mount_is_sent_as_written_and_a_refusal_is_read_as_answered() {
        let served = server().await;
        let client = ApiClient::new(&ClientOpts {
            server: served.base.clone(),
            token: Some(TOKEN.to_string()),
        });

        let config: DriverConfig = serde_json::from_value(serde_json::json!({
            "kind": "memory",
            "readonly": false,
        }))
        .unwrap();
        let added = client
            .create_mount(
                &MountSpec {
                    mount_path: "/scratch",
                    driver_id: Some("scratch-memory"),
                    proxy_id: None,
                    config: config.to_unredacted_json(),
                },
                Wait::Endless,
            )
            .await
            .unwrap();
        assert_eq!(
            (added.mount_path.as_str(), added.driver_id.as_str()),
            ("/scratch", "scratch-memory")
        );

        let error = client
            .create_mount(
                &MountSpec {
                    mount_path: "/scratch",
                    driver_id: None,
                    proxy_id: None,
                    config: config.to_unredacted_json(),
                },
                Wait::Endless,
            )
            .await
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            "server returned HTTP 409 Conflict [VFS_ALREADY_EXISTS]: entry already exists: /scratch"
        );

        // The gateway's own check is told apart by the status: the caller has to present its
        // token, and no drive has to be authorized again.
        let refused = ApiClient::new(&ClientOpts {
            server: served.base.clone(),
            token: Some("SENTINEL-WRONG".to_string()),
        })
        .create_mount(
            &MountSpec {
                mount_path: "/other",
                driver_id: None,
                proxy_id: None,
                config: config.to_unredacted_json(),
            },
            Wait::Endless,
        )
        .await
        .unwrap_err();
        assert!(refused.is_unauthorized(), "{refused}");
    }

    /// A server that cannot be reached is told apart from one that refuses the token: the
    /// latter asks for another token, and nothing else would help.
    #[tokio::test]
    async fn a_server_that_is_not_there_is_told_apart_from_one_that_refuses_the_token() {
        let served = server().await;
        let wrong = ApiClient::new(&ClientOpts {
            server: served.base.clone(),
            token: Some("SENTINEL-WRONG".to_string()),
        });
        let status = wrong.auth_status().await.unwrap();
        assert!(status.auth_required && !status.authenticated);
        let error = wrong.mounts().await.unwrap_err();
        assert!(error.is_unauthorized(), "{error}");
        assert_eq!(
            error.to_string(),
            "server returned HTTP 401 Unauthorized [VFS_AUTH_EXPIRED]: authentication expired: missing or invalid bearer token, basic password or session cookie"
        );

        let elsewhere = ApiClient::new(&ClientOpts {
            server: "http://127.0.0.1:9".to_string(),
            token: Some(TOKEN.to_string()),
        });
        let error = elsewhere.auth_status().await.unwrap_err();
        assert!(matches!(error, ClientError::Connect(_)), "{error}");
        assert!(!error.is_unauthorized());
        assert!(!error.to_string().contains("SENTINEL"), "{error}");
    }

    /// Every call the page of the mounts makes reaches the server and reads what it answers:
    /// what a mount was given in the clear does not come back, and a secret left empty is
    /// kept when the mount is changed.
    #[tokio::test]
    async fn every_call_the_page_of_the_mounts_makes_reaches_the_server_and_reads_what_it_answers()
    {
        let served = server().await;
        let client = ApiClient::new(&ClientOpts {
            server: served.base.clone(),
            token: Some(TOKEN.to_string()),
        });

        let schemas = client.driver_schemas().await.unwrap();
        let kinds: Vec<_> = schemas.iter().map(|schema| schema.kind).collect();
        assert!(kinds.contains(&x_disk_spec::DriverKind::S3));
        assert!(schemas
            .iter()
            .all(|schema| schema.config_schema.is_object()));

        client
            .create_mount(
                &MountSpec {
                    mount_path: "/r2",
                    driver_id: Some("my-r2"),
                    proxy_id: None,
                    config: serde_json::json!({
                        "kind": "s3",
                        "endpoint": "http://127.0.0.1:9",
                        "bucket": "bucket",
                        "region": "auto",
                        "access_key_id": "key-id",
                        "secret_access_key": "SENTINEL-DRIVE-SECRET",
                    }),
                },
                Wait::Ordinary,
            )
            .await
            .unwrap();
        let kept = client.mount_config("/r2").await.unwrap();
        assert_eq!(
            (kept.driver_kind, kept.driver_id.as_str()),
            (x_disk_spec::DriverKind::S3, "my-r2")
        );
        // What was given in the clear is not sent back.
        assert_eq!(kept.redacted_secret_fields, ["secret_access_key"]);
        assert_eq!(kept.config["secret_access_key"], "");
        assert_eq!(kept.config["bucket"], "bucket");

        // Changed with the secret left empty: the server keeps what it has.
        let mut config = kept.config.as_object().cloned().unwrap();
        config.insert("bucket".to_string(), "other".into());
        client
            .update_mount(
                &MountSpec {
                    mount_path: "/r2",
                    driver_id: Some("my-r2"),
                    proxy_id: None,
                    config: serde_json::Value::Object(config),
                },
                Wait::Ordinary,
            )
            .await
            .unwrap();
        let mounts = served.store.list_mounts().await.unwrap();
        let r2 = mounts
            .iter()
            .find(|mount| mount.mount_path == "/r2")
            .unwrap();
        let config: serde_json::Value = serde_json::from_slice(&r2.config_json).unwrap();
        assert_eq!(
            (
                config["bucket"].as_str(),
                config["secret_access_key"].as_str()
            ),
            (Some("other"), Some("SENTINEL-DRIVE-SECRET"))
        );

        // A mount that is not there has no configuration to read.
        let absent = client.mount_config("/nowhere").await.unwrap_err();
        assert_eq!(
            absent.to_string(),
            "server returned HTTP 404 Not Found [VFS_NOT_FOUND]: entry not found: persisted mount config not found: /nowhere"
        );

        client.delete_mount("/r2").await.unwrap();
        // The drive the server started with is still there.
        let left: Vec<_> = client
            .mounts()
            .await
            .unwrap()
            .into_iter()
            .map(|mount| mount.mount_path)
            .collect();
        assert_eq!(left, ["/demo"]);
        let again = client.delete_mount("/r2").await.unwrap_err();
        assert_eq!(
            again.to_string(),
            "server returned HTTP 404 Not Found [VFS_NOT_FOUND]: entry not found: /r2"
        );

        // The keys of the secrets, and never their values.
        let secrets = client.secrets().await.unwrap();
        assert_eq!(
            (secrets.database_kind, secrets.secrets.len()),
            (DatabaseKind::Sqlite, 0)
        );

        // This server was not asked to mount a directory of its host, and says so.
        let refused = client
            .start_local_mount(&StartLocalMountRequest::default())
            .await
            .unwrap_err();
        assert_eq!(
            refused.to_string(),
            "server returned HTTP 501 Not Implemented [VFS_UNSUPPORTED]: unsupported operation: host local mount controller is not enabled on this server"
        );
        let refused = client.stop_local_mount().await.unwrap_err();
        assert_eq!(
            refused.to_string(),
            "server returned HTTP 501 Not Implemented [VFS_UNSUPPORTED]: unsupported operation: host local mount controller is not enabled on this server"
        );
    }

    /// Every call the overview makes reaches the server and reads what it answers; a mount's
    /// credentials arrive as they were sent; and the stream tells of every mount before its
    /// first snapshot.
    #[tokio::test]
    async fn every_call_the_overview_makes_reaches_the_server_and_reads_what_it_answers() {
        let served = server().await;
        let client = ApiClient::new(&ClientOpts {
            server: served.base.clone(),
            token: Some(TOKEN.to_string()),
        });

        let status = client.auth_status().await.unwrap();
        assert!(status.auth_required && status.authenticated);
        let health = client.health().await.unwrap();
        assert_eq!(health.mount_count, 1);
        assert_eq!(health.database_kind, Some(DatabaseKind::Sqlite));
        assert_eq!(client.mounts().await.unwrap().len(), 1);
        // No one asked this server to mount a directory of the host.
        assert!(!client.local_mount().await.unwrap().supported);

        // An S3 drive is built without asking it anything: the endpoint need not answer.
        client
            .create_mount(
                &MountSpec {
                    mount_path: "/r2",
                    driver_id: None,
                    proxy_id: None,
                    config: serde_json::json!({
                        "kind": "s3",
                        "endpoint": "http://127.0.0.1:9",
                        "bucket": "bucket",
                        "region": "auto",
                        "access_key_id": "key-id",
                        "secret_access_key": "SENTINEL-DRIVE-SECRET",
                        "prefix": null,
                        "enable_direct_link": false,
                    }),
                },
                Wait::Ordinary,
            )
            .await
            .unwrap();
        // What the server keeps is what was sent, not the placeholder a `SecretString` says.
        let kept = served.store.list_mounts().await.unwrap();
        let r2 = kept.iter().find(|mount| mount.mount_path == "/r2").unwrap();
        let config: serde_json::Value = serde_json::from_slice(&r2.config_json).unwrap();
        assert_eq!(config["secret_access_key"], "SENTINEL-DRIVE-SECRET");

        // The stream tells of every mount first, then takes the first snapshot.
        let mut stream = client.metrics_stream().await.unwrap();
        let mut told = Vec::new();
        for _ in 0..2 {
            match stream.next_event().await.unwrap() {
                Some(StreamEvent::Credential(event)) => told.push(event.mount_path),
                other => panic!("every mount is told of first, got {other:?}"),
            }
        }
        told.sort();
        assert_eq!(told, vec!["/demo", "/r2"]);
        match stream.next_event().await.unwrap() {
            Some(StreamEvent::Metrics(snapshot)) => assert_eq!(snapshot.active_mounts, 2),
            other => panic!("then comes a snapshot, got {other:?}"),
        }
    }

    /// The pages of the secrets and the proxies read and change what the server keeps. A
    /// secret's value and a proxy's password go in, and never come back out; a proxy changed
    /// without a password keeps the one the server has only where asked to; a key with
    /// characters of a path in it reaches the server as it was written.
    #[tokio::test]
    async fn every_call_the_pages_of_the_secrets_and_the_proxies_make_reaches_the_server() {
        let served = server().await;
        let client = ApiClient::new(&ClientOpts {
            server: served.base.clone(),
            token: Some(TOKEN.to_string()),
        });

        // Nothing kept yet, in a database to keep it in.
        let secrets = client.secrets().await.unwrap();
        assert_eq!(
            (secrets.database_kind, secrets.secrets.len()),
            (DatabaseKind::Sqlite, 0)
        );
        let proxies = client.proxies().await.unwrap();
        assert_eq!(
            (proxies.database_kind, proxies.proxies.len()),
            (DatabaseKind::Sqlite, 0)
        );

        // A secret is saved. No mount takes a credential from it, so none was built again.
        let key = "演示 密钥?with spaces";
        let saved = client
            .put_secret(key, "SENTINEL-SECRET-VALUE", Some("一个演示密钥"))
            .await
            .unwrap();
        assert_eq!(
            (
                saved.secret.key.as_str(),
                saved.secret.description.as_deref(),
                saved.mounts.len()
            ),
            (key, Some("一个演示密钥"), 0)
        );
        assert_eq!(client.secrets().await.unwrap().secrets, [saved.secret]);
        // What the server keeps is the value itself.
        let kept = served.store.get_secret(key).await.unwrap();
        assert_eq!(
            kept.map(|bytes| String::from_utf8(bytes).unwrap()),
            Some("SENTINEL-SECRET-VALUE".to_string())
        );

        client.delete_secret(key).await.unwrap();
        assert!(client.secrets().await.unwrap().secrets.is_empty());
        let absent = client.delete_secret(key).await.unwrap_err();
        assert_eq!(
            absent.to_string(),
            format!("server returned HTTP 404 Not Found [VFS_NOT_FOUND]: entry not found: secret not found: {key}")
        );
        // A key may not hold a slash.
        let refused = client.put_secret("a/b", "x", None).await.unwrap_err();
        assert_eq!(
            refused.to_string(),
            "server returned HTTP 400 Bad Request [VFS_INVALID_PATH]: invalid path: invalid secret key: a/b"
        );

        fn request(password: Option<&str>, keep: bool) -> ProxySpec<'_> {
            ProxySpec {
                name: "公司代理",
                protocol: x_disk_spec::ProxyProtocol::Http,
                host: "127.0.0.1",
                port: 18080,
                username: Some("demo"),
                password,
                keep_existing_password: keep,
                no_proxy: Some("localhost,127.0.0.1"),
                description: Some("演示"),
            }
        }
        let saved = client
            .put_proxy("corp", &request(Some("SENTINEL-PROXY-PASSWORD"), false))
            .await
            .unwrap();
        assert_eq!(
            (
                saved.id.as_str(),
                saved.endpoint.as_str(),
                saved.has_password,
                saved.username.as_deref()
            ),
            ("corp", "http://127.0.0.1:18080", true, Some("demo"))
        );
        assert_eq!(
            client.proxies().await.unwrap().proxies,
            std::slice::from_ref(&saved)
        );
        // What is said of a proxy says whether it has a password, never what it is.
        assert!(!format!("{saved:?}").contains("SENTINEL-PROXY-PASSWORD"));
        let sent = request(Some("SENTINEL-PROXY-PASSWORD"), false);
        assert!(!format!("{sent:?}").contains("SENTINEL-PROXY-PASSWORD"));

        // Changed without a password: kept where asked, gone where not.
        assert!(
            client
                .put_proxy("corp", &request(None, true))
                .await
                .unwrap()
                .has_password
        );
        assert!(
            !client
                .put_proxy("corp", &request(None, false))
                .await
                .unwrap()
                .has_password
        );

        client.delete_proxy("corp").await.unwrap();
        assert!(client.proxies().await.unwrap().proxies.is_empty());
        let absent = client.delete_proxy("corp").await.unwrap_err();
        assert_eq!(
            absent.to_string(),
            "server returned HTTP 404 Not Found [VFS_NOT_FOUND]: entry not found: proxy not found: corp"
        );
    }

    /// What a directory holds, by name.
    fn listed(entries: &[x_disk_spec::EntryMeta]) -> Vec<&str> {
        entries.iter().map(|entry| entry.name.as_str()).collect()
    }

    /// Where a path is under the WebDAV gateway: its segments written so that whatever is in
    /// a name travels as it was written.
    #[test]
    fn a_path_is_written_under_the_gateway_segment_by_segment() {
        assert_eq!(dav_path("/"), "/dav/");
        assert_eq!(dav_path("//demo"), "/dav/demo");
        assert_eq!(dav_path("/demo"), "/dav/demo");
        assert_eq!(
            dav_path("/demo/a b+c%d&e?f#g 中文"),
            "/dav/demo/a%20b%2Bc%25d%26e%3Ff%23g%20%E4%B8%AD%E6%96%87"
        );
    }

    /// Every way the console has of changing what a drive holds reaches the gateway, and a
    /// name with whatever in it comes back as it was written.
    #[tokio::test]
    async fn every_way_of_changing_a_file_reaches_the_server_unchanged() {
        let served = server().await;
        let client = ApiClient::new(&ClientOpts {
            server: served.base.clone(),
            token: Some(TOKEN.to_string()),
        });

        // The root holds the drive, as a directory.
        let root = client.list("/", false).await.unwrap();
        assert_eq!(listed(&root.entries), ["demo"]);
        assert_eq!(root.entries[0].kind, EntryKind::Directory);

        // A directory is made; making it again is refused, and said so.
        let folder = "/demo/a b+c%d&e?f#g 目录";
        client.make_directory(folder).await.unwrap();
        let again = client.make_directory(folder).await.unwrap_err();
        assert_eq!(
            again.to_string(),
            "server returned HTTP 409 Conflict: entry already exists: /a b+c%d&e?f#g 目录"
        );
        assert!(!again.is_unauthorized());

        // A file is written to it, from a stream with its length said.
        let file = format!("{folder}/中文 文件+1.txt");
        let content: Vec<u8> = (0..300_000u32).map(|at| (at % 251) as u8).collect();
        let sent = content.clone();
        let stream = futures::stream::once(async move { Ok::<_, std::io::Error>(sent) });
        let request = client.upload(
            &file,
            Some(content.len() as u64),
            reqwest::Body::wrap_stream(stream),
        );
        client.sent(request).await.unwrap();

        // It is listed, as it was named.
        let held = client.list(folder, true).await.unwrap();
        assert_eq!(listed(&held.entries), ["中文 文件+1.txt"]);
        assert_eq!(held.entries[0].path, file);
        assert_eq!(held.entries[0].size, content.len() as u64);
        assert_eq!(held.entries[0].kind, EntryKind::File);
        // A directory that is not there is said not to be, by its name inside the drive.
        let absent = client.list("/demo/nope", false).await.unwrap_err();
        assert_eq!(
            absent.to_string(),
            "server returned HTTP 404 Not Found [VFS_NOT_FOUND]: entry not found: /nope"
        );

        // Read back through the gateway, a block at a time.
        let mut response = client.started_download(&file).await.unwrap();
        assert_eq!(response.content_length(), Some(content.len() as u64));
        let mut back = Vec::new();
        while let Some(block) = response.chunk().await.unwrap() {
            back.extend_from_slice(&block);
        }
        assert_eq!(back, content);

        // Renamed, and not over what is there: a second rename to the same name is refused.
        let renamed = format!("{folder}/改名.txt");
        client.move_entry(&file, &renamed).await.unwrap();
        let over = client.move_entry(&renamed, &renamed).await.unwrap_err();
        assert_eq!(
            over.to_string(),
            "server returned HTTP 412 Precondition Failed"
        );
        // Copied, and not over what is there either.
        let copied = "/demo/副本.txt";
        client.copy_entry(&renamed, copied).await.unwrap();
        assert_eq!(
            client
                .copy_entry(&renamed, copied)
                .await
                .unwrap_err()
                .to_string(),
            "server returned HTTP 412 Precondition Failed"
        );
        let demo = client.list("/demo", false).await.unwrap();
        assert_eq!(listed(&demo.entries), ["a b+c%d&e?f#g 目录", "副本.txt"]);

        // Taken away: a file, then the directory with what is in it.
        client.delete_entry(copied).await.unwrap();
        client.delete_entry(folder).await.unwrap();
        assert!(client
            .list("/demo", false)
            .await
            .unwrap()
            .entries
            .is_empty());
        assert_eq!(
            client.delete_entry(copied).await.unwrap_err().to_string(),
            "server returned HTTP 404 Not Found: entry not found: /副本.txt"
        );

        // The gateway's token guards the files as it guards the rest.
        let stranger = ApiClient::new(&ClientOpts {
            server: served.base.clone(),
            token: Some("SENTINEL-NOT-THE-TOKEN".to_string()),
        });
        let refused = stranger.make_directory("/demo/x").await.unwrap_err();
        assert!(refused.is_unauthorized());
        let refused = stranger.started_download("/demo/x").await.unwrap_err();
        assert!(refused.is_unauthorized());
    }

    /// Whether something is on the drive is had from the drive when it is asked, and not
    /// from what the server read before: a file that came to the drive by another way since
    /// its directory was read is found by asking, and by no listing that is not refreshed.
    #[tokio::test]
    async fn a_file_written_behind_the_server_is_found_by_asking_the_drive() {
        let dir = tempfile::tempdir().unwrap();
        let vfs = std::sync::Arc::new(x_disk_core::VfsService::new());
        std::fs::create_dir(dir.path().join("drive")).unwrap();
        vfs.mount(
            x_disk_core::VfsPath::parse("/disk").unwrap(),
            x_disk_drivers::create_local_driver("disk", dir.path().join("drive"), false).unwrap(),
        )
        .unwrap();
        let served = testing::serving(vfs).await;
        let client = ApiClient::new(&ClientOpts {
            server: served.base.clone(),
            token: Some(TOKEN.to_string()),
        });

        assert!(!client.is_there("/disk/late.bin").await.unwrap());
        assert!(client
            .list("/disk", false)
            .await
            .unwrap()
            .entries
            .is_empty());
        std::fs::write(dir.path().join("drive").join("late.bin"), b"late").unwrap();
        // What the server read before is what it says still.
        assert!(client
            .list("/disk", false)
            .await
            .unwrap()
            .entries
            .is_empty());
        assert!(client.is_there("/disk/late.bin").await.unwrap());

        // What is nowhere, and a place where no drive is, are both nowhere.
        assert!(!client.is_there("/disk/never.bin").await.unwrap());
        assert!(!client.is_there("/nowhere/late.bin").await.unwrap());

        // The gateway's token guards the asking as it guards the rest.
        let stranger = ApiClient::new(&ClientOpts {
            server: served.base.clone(),
            token: Some("SENTINEL-NOT-THE-TOKEN".to_string()),
        });
        assert!(stranger
            .is_there("/disk/late.bin")
            .await
            .unwrap_err()
            .is_unauthorized());
    }

    /// An upload whose stream breaks off before the end is refused by the gateway, and
    /// nothing of it is left on the drive (`vfs-semantics.md`, section 3).
    #[tokio::test]
    async fn an_upload_that_breaks_off_leaves_nothing_on_the_drive() {
        let served = server().await;
        let client = ApiClient::new(&ClientOpts {
            server: served.base.clone(),
            token: Some(TOKEN.to_string()),
        });
        let blocks = vec![
            Ok::<_, std::io::Error>(vec![7u8; 300_000]),
            Ok(vec![7u8; 300_000]),
            Err(std::io::Error::new(
                std::io::ErrorKind::Interrupted,
                "SENTINEL-CUT-OFF",
            )),
        ];
        let request = client.upload(
            "/demo/half.txt",
            Some(900_000),
            reqwest::Body::wrap_stream(futures::stream::iter(blocks)),
        );
        let refused = client.sent(request).await.unwrap_err();
        // What is said of it does not quote the stream's own words as a server's.
        assert!(
            matches!(refused, ClientError::Read(_) | ClientError::Connect(_)),
            "{refused:?}"
        );
        assert!(client.list("/demo", true).await.unwrap().entries.is_empty());
        let absent = client.started_download("/demo/half.txt").await.unwrap_err();
        assert_eq!(
            absent.to_string(),
            "server returned HTTP 404 Not Found: entry not found: /half.txt"
        );
    }
}
