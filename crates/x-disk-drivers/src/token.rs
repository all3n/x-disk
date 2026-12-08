//! One manager of OAuth 2.0 access tokens for every provider the drivers use: it hands the
//! token out, renews it ahead of time, gives back what the provider rotates, and says how the
//! last renewal went. It also sends what the drivers send: again when the drive refused the
//! token, again while the drive was too busy (`vfs-semantics.md`, section 15).

use std::future::Future;
use std::sync::{Arc, Mutex as StdMutex, PoisonError, RwLock as StdRwLock, Weak};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use reqwest::{Client, RequestBuilder, Response, StatusCode};
use serde::Deserialize;
use tokio::sync::{Mutex, RwLock};
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tracing::warn;
use x_disk_core::CredentialSink;
use x_disk_spec::{
    BaiduDriverConfig, CredentialState, CredentialStatus, GDriveDriverConfig, SecretString,
    VfsError, VfsResult,
};

use crate::proxy::request_failed;

/// The longest a token is kept before it runs out that it is no longer handed out. A token
/// that lives less than four minutes keeps the last quarter of its life instead.
const MARGIN: Duration = Duration::from_secs(60);

/// How long a failed renewal waits before it is tried again; the wait doubles each time.
const FIRST_RETRY: Duration = Duration::from_secs(2);
const LONGEST_RETRY: Duration = Duration::from_secs(5 * 60);

/// How often a read is sent while the drive is too busy or the network broke, and the wait
/// before the second time; the wait doubles each time.
const READ_TRIES: usize = 3;
const FIRST_READ_WAIT: Duration = Duration::from_millis(300);

/// The field of a mount's configuration that a refresh token is given in.
pub const REFRESH_TOKEN_FIELD: &str = "refresh_token";

/// The life of an access token a provider did not state: Baidu's is a month, Google's an hour.
const BAIDU_TOKEN_LIFETIME_SECS: u64 = 30 * 24 * 60 * 60;
const GOOGLE_TOKEN_LIFETIME_SECS: u64 = 60 * 60;

/// How a provider takes a request for an access token.
#[derive(Debug, Clone, Copy)]
pub enum TokenRequest {
    /// `GET`, with the grant in the query string.
    Query,
    /// `POST`, with the grant as a form.
    Form,
}

/// Where a provider is asked for an access token, and in whose name.
#[derive(Debug, Clone)]
pub struct TokenProvider {
    /// What the provider is called in errors.
    pub name: &'static str,
    pub endpoint: String,
    pub request: TokenRequest,
    pub client_id: String,
    pub client_secret: SecretString,
    /// The life of a token the provider did not state.
    pub default_expires_in: u64,
}

impl TokenProvider {
    /// Baidu Netdisk, asked at `endpoint`.
    #[cfg(feature = "baidu")]
    pub fn baidu(cfg: &BaiduDriverConfig, endpoint: impl Into<String>) -> Self {
        Self {
            name: "baidu",
            endpoint: endpoint.into(),
            request: TokenRequest::Query,
            client_id: cfg.app_key.clone(),
            client_secret: cfg.secret_key.clone(),
            default_expires_in: BAIDU_TOKEN_LIFETIME_SECS,
        }
    }

    /// Google Drive, asked at `endpoint`.
    #[cfg(feature = "gdrive")]
    pub fn google(cfg: &GDriveDriverConfig, endpoint: impl Into<String>) -> Self {
        Self {
            name: "google",
            endpoint: endpoint.into(),
            request: TokenRequest::Form,
            client_id: cfg.client_id.clone(),
            client_secret: cfg.client_secret.clone(),
            default_expires_in: GOOGLE_TOKEN_LIFETIME_SECS,
        }
    }
}

/// Keeps the access token of one mount and renews it with the refresh token.
pub struct TokenManager {
    kept: Arc<Kept>,
}

/// What the manager holds, shared with the task that renews ahead of time.
struct Kept {
    provider: TokenProvider,
    refresh_token: RwLock<SecretString>,
    http: Client,
    /// The access token, for as long as it is worth handing out.
    token: RwLock<Option<Cached>>,
    /// What became of the last renewal.
    last: StdRwLock<Last>,
    /// Held while a renewal is under way: renewals go one at a time.
    renewing: Mutex<()>,
    sink: StdRwLock<Option<Arc<dyn CredentialSink>>>,
    /// What the control plane is told of the credentials, kept current with the rest.
    told: StdRwLock<CredentialStatus>,
    /// The task renewing ahead of time, while there is one.
    ahead: StdMutex<Option<JoinHandle<()>>>,
}

struct Cached {
    access_token: String,
    issued: Instant,
    expires: Instant,
    /// The same moment on the wall clock, for the control plane.
    expires_at: SystemTime,
}

/// What became of the last renewal.
enum Last {
    /// Nothing was asked yet.
    Nothing,
    Renewed,
    /// The provider would not take the refresh token.
    Refused(String),
    /// The provider could not be asked, or did not answer well: `tries` times in a row, the
    /// last one at `at`.
    Failed {
        tries: u32,
        at: Instant,
    },
}

/// When `Kept::renew` may reuse the cached access token instead of asking the provider.
#[derive(Clone, Copy, PartialEq, Eq)]
enum RenewPolicy {
    /// Foreground request: reuse as long as the token has more than `kept_for` left.
    OnDemand,
    /// Background proactive renewal: reuse only if the token has not yet reached 3/4 of its life.
    Ahead,
    /// Explicit credential check: always ask the provider.
    Check,
}

/// What a provider answers, whether it grants a token or says why it does not.
#[derive(Debug, Default, Deserialize)]
struct Answer {
    #[serde(default)]
    access_token: Option<String>,
    #[serde(default)]
    expires_in: Option<u64>,
    #[serde(default)]
    refresh_token: Option<String>,
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    error_description: Option<String>,
}

impl TokenManager {
    pub fn new(provider: TokenProvider, refresh_token: SecretString, http: Client) -> Self {
        Self {
            kept: Arc::new(Kept {
                provider,
                refresh_token: RwLock::new(refresh_token),
                http,
                token: RwLock::new(None),
                last: StdRwLock::new(Last::Nothing),
                renewing: Mutex::new(()),
                sink: StdRwLock::new(None),
                told: StdRwLock::new(CredentialStatus::UNKNOWN),
                ahead: StdMutex::new(None),
            }),
        }
    }

    /// The access token, renewed when it has run out or is about to.
    pub async fn access_token(&self) -> VfsResult<String> {
        self.kept.access_token().await
    }

    /// Drops the access token: the next one asked for is a new one.
    pub async fn invalidate(&self) {
        self.kept.invalidate().await;
    }

    /// Drops the access token only if it is still `stale`, avoiding wiping a fresher token
    /// acquired concurrently by another caller.
    pub async fn invalidate_if(&self, stale: &str) {
        self.kept.invalidate_if(stale).await;
    }

    /// Asks the provider whether it takes the refresh token the manager was built with. The
    /// control plane asks before the driver is mounted in place of a running one
    /// (`vfs-semantics.md`, section 15); what the provider rotates is handed over all the same.
    pub async fn check(&self) -> VfsResult<()> {
        self.kept.renew(RenewPolicy::Check).await.map(|_| ())
    }

    /// What the drive said of the credentials, for the control plane.
    pub fn credentials(&self) -> CredentialStatus {
        self.kept
            .told
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Where a refresh token the provider rotates is handed to.
    pub fn set_sink(&self, sink: Arc<dyn CredentialSink>) {
        *self
            .kept
            .sink
            .write()
            .unwrap_or_else(PoisonError::into_inner) = Some(sink);
    }

    /// Puts a token in the manager's hand as a provider would have, for a test that is not
    /// about the provider.
    #[cfg(test)]
    pub(crate) async fn seed(&self, access_token: &str, expires_in: u64) {
        self.kept.seed(access_token, expires_in).await;
    }

    /// Begins renewing the token ahead of time: the first one at once, each one after three
    /// quarters of its life, and a renewal that failed after a wait. It ends with the manager.
    pub fn renew_ahead(&self) {
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let mut ahead = self
            .kept
            .ahead
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if ahead.as_ref().is_some_and(|task| !task.is_finished()) {
            return;
        }
        *ahead = Some(runtime.spawn(keep_ahead(Arc::downgrade(&self.kept))));
    }

    /// Runs `call`, and once more with a new token when the drive refused the token it was
    /// given, so the caller never sees that refusal. `call` asks for the token itself: when the
    /// provider refuses to renew it either, that is what the caller is told.
    pub async fn authorized<T, F, Fut>(&self, call: F) -> VfsResult<T>
    where
        F: Fn() -> Fut,
        Fut: Future<Output = VfsResult<T>>,
    {
        match call().await {
            Err(err @ VfsError::CredentialExpired(_)) => {
                self.invalidate().await;
                // Sending it again would only be refused again.
                if self.kept.last_is_refused() {
                    return Err(err);
                }
                call().await
            }
            other => other,
        }
    }

    /// Runs `call` with the current access token, and once more with a fresh token if the drive
    /// rejected that specific token, without clobbering a token concurrently refreshed by another
    /// request.
    pub async fn authorized_with_token<T, F, Fut>(&self, call: F) -> VfsResult<T>
    where
        F: Fn(String) -> Fut,
        Fut: Future<Output = VfsResult<T>>,
    {
        let token = self.access_token().await?;
        match call(token.clone()).await {
            Err(err @ VfsError::CredentialExpired(_)) => {
                self.invalidate_if(&token).await;
                if self.kept.last_is_refused() {
                    return Err(err);
                }
                let fresh = self.access_token().await?;
                call(fresh).await
            }
            other => other,
        }
    }
}

impl Drop for TokenManager {
    fn drop(&mut self) {
        if let Some(task) = self
            .kept
            .ahead
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
        {
            task.abort();
        }
    }
}

impl Kept {
    async fn access_token(&self) -> VfsResult<String> {
        if let Some(token) = self.held().await {
            return Ok(token);
        }
        self.renew(RenewPolicy::OnDemand).await
    }

    async fn invalidate(&self) {
        *self.token.write().await = None;
    }

    async fn invalidate_if(&self, stale: &str) {
        let mut token = self.token.write().await;
        if token
            .as_ref()
            .is_some_and(|cached| cached.access_token == stale)
        {
            *token = None;
        }
    }

    /// The access token while it is worth handing out.
    async fn held(&self) -> Option<String> {
        let token = self.token.read().await;
        match token.as_ref() {
            Some(token) if Instant::now() + kept_for(token) < token.expires => {
                Some(token.access_token.clone())
            }
            _ => None,
        }
    }

    /// The access token while it has not yet reached its proactive 3/4 renewal deadline.
    async fn held_ahead(&self) -> Option<String> {
        let token = self.token.read().await;
        match token.as_ref() {
            Some(token) if Instant::now() < ahead_due(token) => Some(token.access_token.clone()),
            _ => None,
        }
    }

    async fn renew(&self, policy: RenewPolicy) -> VfsResult<String> {
        // One at a time: whoever waited finds the token the one before it obtained.
        let _renewing = self.renewing.lock().await;
        if let Last::Refused(reason) = &*self.last.read().unwrap_or_else(PoisonError::into_inner) {
            return Err(VfsError::CredentialExpired(reason.clone()));
        }
        match policy {
            RenewPolicy::OnDemand => {
                if let Some(token) = self.held().await {
                    return Ok(token);
                }
            }
            RenewPolicy::Ahead => {
                if let Some(token) = self.held_ahead().await {
                    return Ok(token);
                }
            }
            RenewPolicy::Check => {}
        }

        let refresh_token = self.refresh_token.read().await.clone();
        let (access_token, expires_in, rotated) = match self.ask(&refresh_token).await {
            Ok(granted) => granted,
            Err(VfsError::CredentialExpired(said)) => {
                warn!(
                    provider = self.provider.name,
                    error = %said,
                    "the drive would not renew the access token; the mount has to be authorized again"
                );
                *self.last.write().unwrap_or_else(PoisonError::into_inner) =
                    Last::Refused(said.clone());
                // Whatever token is left still runs out at its time, and renewing it is over.
                self.tell(CredentialStatus {
                    state: CredentialState::Expired,
                    reason: Some(said.clone()),
                    expires_at_ms: self.running_out_at().await,
                });
                return Err(VfsError::CredentialExpired(said));
            }
            Err(VfsError::Backend(said)) => {
                let tries = match &*self.last.read().unwrap_or_else(PoisonError::into_inner) {
                    Last::Failed { tries, .. } => tries + 1,
                    _ => 1,
                };
                *self.last.write().unwrap_or_else(PoisonError::into_inner) = Last::Failed {
                    tries,
                    at: Instant::now(),
                };
                // A token still worth handing out is never renewed: what is in hand runs out
                // or is gone, and could not be replaced.
                self.tell(CredentialStatus {
                    state: CredentialState::Expiring,
                    reason: Some(said.clone()),
                    expires_at_ms: self.running_out_at().await,
                });
                return Err(VfsError::Backend(said));
            }
            Err(err) => return Err(err),
        };

        // What the provider rotated is used from here on, and kept where the old one came from.
        if let Some(rotated) = rotated {
            *self.refresh_token.write().await = rotated.clone();
            let sink = self
                .sink
                .read()
                .unwrap_or_else(PoisonError::into_inner)
                .clone();
            if let Some(sink) = sink {
                sink.rotated(REFRESH_TOKEN_FIELD, rotated);
            }
        }

        *self.last.write().unwrap_or_else(PoisonError::into_inner) = Last::Renewed;
        let issued = Instant::now();
        let life = Duration::from_secs(expires_in);
        let expires_at = SystemTime::now() + life;
        *self.token.write().await = Some(Cached {
            access_token: access_token.clone(),
            issued,
            expires: issued + life,
            expires_at,
        });
        self.tell(CredentialStatus {
            state: CredentialState::Valid,
            reason: None,
            expires_at_ms: Some(unix_ms(expires_at)),
        });
        Ok(access_token)
    }

    /// When the token in hand runs out, as the control plane tells time.
    async fn running_out_at(&self) -> Option<u64> {
        self.token
            .read()
            .await
            .as_ref()
            .map(|token| unix_ms(token.expires_at))
    }

    fn tell(&self, status: CredentialStatus) {
        *self.told.write().unwrap_or_else(PoisonError::into_inner) = status;
    }

    /// Asks the provider for an access token in exchange for `refresh_token`.
    async fn ask(
        &self,
        refresh_token: &SecretString,
    ) -> VfsResult<(String, u64, Option<SecretString>)> {
        let provider = &self.provider;
        let grant = [
            ("grant_type", "refresh_token"),
            ("refresh_token", refresh_token.expose_secret()),
            ("client_id", provider.client_id.as_str()),
            ("client_secret", provider.client_secret.expose_secret()),
        ];
        let request = match provider.request {
            TokenRequest::Query => self.http.get(&provider.endpoint).query(&grant),
            TokenRequest::Form => self.http.post(&provider.endpoint).form(&grant),
        };
        let name = provider.name;
        let response = request
            .timeout(Duration::from_secs(30))
            .send()
            .await
            .map_err(|err| request_failed(format!("{name} oauth request failed"), err))?;
        let status = response.status();
        let body = response
            .text()
            .await
            .map_err(|err| request_failed(format!("{name} oauth body read failed"), err))?;

        let answer: Answer = serde_json::from_str(&body).unwrap_or_default();
        let code = answer.error.as_deref();
        if !status.is_success() || code.is_some() {
            if status.as_u16() == 401
                || matches!(
                    code,
                    Some(
                        "invalid_grant"
                            | "expired_token"
                            | "invalid_client"
                            | "unauthorized_client"
                    )
                )
            {
                return Err(VfsError::CredentialExpired(
                    answer
                        .error_description
                        .unwrap_or_else(|| format!("{name} OAuth refresh token expired")),
                ));
            }
            if let Some(code) = code {
                return Err(VfsError::Backend(format!(
                    "{name} oauth endpoint returned error {code}: {}",
                    answer.error_description.as_deref().unwrap_or("")
                )));
            }
            return Err(VfsError::Backend(format!(
                "{name} oauth endpoint returned HTTP {status}"
            )));
        }

        let access_token = answer
            .access_token
            .filter(|token| !token.is_empty())
            .ok_or_else(|| {
                VfsError::Backend(format!("invalid {name} oauth JSON: no access token"))
            })?;
        let rotated = answer
            .refresh_token
            .map(|token| token.trim().to_owned())
            .filter(|token| !token.is_empty() && token != refresh_token.expose_secret())
            .map(SecretString::new);
        Ok((
            access_token,
            answer.expires_in.unwrap_or(provider.default_expires_in),
            rotated,
        ))
    }

    #[cfg(test)]
    async fn seed(&self, access_token: &str, expires_in: u64) {
        let issued = Instant::now();
        let life = Duration::from_secs(expires_in);
        let expires_at = SystemTime::now() + life;
        *self.token.write().await = Some(Cached {
            access_token: access_token.to_owned(),
            issued,
            expires: issued + life,
            expires_at,
        });
        *self.last.write().unwrap_or_else(PoisonError::into_inner) = Last::Renewed;
        self.tell(CredentialStatus {
            state: CredentialState::Valid,
            reason: None,
            expires_at_ms: Some(unix_ms(expires_at)),
        });
    }

    fn last_is_refused(&self) -> bool {
        matches!(
            &*self.last.read().unwrap_or_else(PoisonError::into_inner),
            Last::Refused(_)
        )
    }

    /// When the token is next to be renewed: at once when nothing was asked yet, after three
    /// quarters of its life, or after a renewal that failed has waited.
    async fn due(&self) -> Instant {
        let now = Instant::now();
        // Taken off the lock before anything is awaited.
        let when = match &*self.last.read().unwrap_or_else(PoisonError::into_inner) {
            Last::Nothing => None,
            Last::Renewed => Some(None),
            // Nothing would bring it back but the user; the driver is rebuilt instead.
            Last::Refused(_) => Some(Some(now + Duration::from_secs(365 * 24 * 60 * 60))),
            Last::Failed { tries, at, .. } => Some(Some(wait_for(*at, *tries))),
        };
        match when {
            None => now,
            Some(Some(at)) => at.max(now),
            Some(None) => {
                // With no token left there is one to get at once: the drive refused it, or it
                // was dropped.
                let token = self.token.read().await;
                token.as_ref().map(ahead_due).unwrap_or(now).max(now)
            }
        }
    }
}

/// Three quarters through `token`'s life, when proactive renewal starts.
fn ahead_due(token: &Cached) -> Instant {
    let life = token.expires.saturating_duration_since(token.issued);
    token.issued + life * 3 / 4
}

/// A moment on the wall clock as milliseconds since the Unix epoch.
fn unix_ms(at: SystemTime) -> u64 {
    at.duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_millis() as u64)
}

/// How long before it runs out that `token` is no longer handed out.
fn kept_for(token: &Cached) -> Duration {
    MARGIN.min(token.expires.saturating_duration_since(token.issued) / 4)
}

/// When a renewal that failed `tries` times in a row, the last time at `at`, is tried again.
fn wait_for(at: Instant, tries: u32) -> Instant {
    let waits = FIRST_RETRY.saturating_mul(1 << tries.min(17).saturating_sub(1));
    at + waits.min(LONGEST_RETRY)
}

/// Renews the token whenever it comes due, for as long as the manager lives.
async fn keep_ahead(kept: Weak<Kept>) {
    loop {
        let due = match kept.upgrade() {
            Some(kept) => {
                if kept.last_is_refused() {
                    return;
                }
                kept.due().await
            }
            None => return,
        };
        tokio::time::sleep_until(due).await;
        let Some(kept) = kept.upgrade() else {
            return;
        };
        if kept.last_is_refused() {
            return;
        }
        // A request renewed it meanwhile, or made it due later.
        if kept.due().await > Instant::now() {
            continue;
        }
        let _ = kept.renew(RenewPolicy::Ahead).await;
    }
}

/// Sends a request that means the same when it is sent again, and sends it again while the
/// drive is too busy or the network broke: `429`, `408`, `5xx`, or a request that did not
/// arrive. At most [`READ_TRIES`] times. The last answer is returned as it is, for the caller
/// to name it.
pub async fn send_again(request: RequestBuilder, what: &str) -> VfsResult<Response> {
    let mut request = request;
    let mut wait = FIRST_READ_WAIT;
    let mut tries_left = READ_TRIES - 1;
    loop {
        // A request that cannot be copied cannot be sent again either.
        let again = request.try_clone();
        let last = again.is_none() || tries_left == 0;
        match request.send().await {
            Ok(response) => {
                if last || !too_busy(response.status()) {
                    return Ok(response);
                }
            }
            Err(err) => {
                let failed = request_failed(format!("{what} failed"), err);
                if last {
                    return Err(failed);
                }
            }
        }
        request = again.unwrap_or_else(|| unreachable!("copied a moment ago"));
        tries_left -= 1;
        tokio::time::sleep(wait).await;
        wait *= 2;
    }
}

/// Whether a status says the drive is too busy to answer this request now, and not that the
/// request is wrong.
fn too_busy(status: StatusCode) -> bool {
    let status = status.as_u16();
    status == 429 || status == 408 || (500..600).contains(&status)
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex as StdMutex};
    use std::time::Instant;

    use axum::body::Body;
    use axum::extract::State;
    use axum::http::{Method, Request, StatusCode};
    use axum::response::IntoResponse;
    use axum::Router;
    use x_disk_spec::{BaiduDriverConfig, GDriveDriverConfig};

    use super::*;
    use crate::test_support::refused_address;

    /// How the mock provider answers the `n`-th request, given as `METHOD /path?query`, with
    /// the body of a form after it.
    type Reply = Arc<dyn Fn(usize, &str) -> (StatusCode, serde_json::Value) + Send + Sync>;

    #[derive(Default)]
    struct Asked {
        count: AtomicUsize,
        /// Every request as it came, with when.
        requests: StdMutex<Vec<(String, Instant)>>,
    }

    #[derive(Clone)]
    struct Served {
        asked: Arc<Asked>,
        reply: Reply,
        delay: Duration,
    }

    /// Serves a provider that answers with `reply`, each request taking `delay`.
    async fn provider(reply: Reply, delay: Duration) -> (String, Arc<Asked>) {
        let asked = Arc::new(Asked::default());
        let app = Router::new().fallback(
            |State(state): State<Served>, request: Request<Body>| async move {
                let method = request.method().clone();
                let uri = request.uri().clone();
                let body = axum::body::to_bytes(request.into_body(), 64 * 1024)
                    .await
                    .unwrap_or_default();
                let mut line = format!("{method} {uri}");
                if method == Method::POST {
                    line.push(' ');
                    line.push_str(&String::from_utf8_lossy(&body));
                }
                let n = state.asked.count.fetch_add(1, Ordering::SeqCst) + 1;
                state
                    .asked
                    .requests
                    .lock()
                    .unwrap()
                    .push((line.clone(), Instant::now()));
                if !state.delay.is_zero() {
                    tokio::time::sleep(state.delay).await;
                }
                let (status, body) = (state.reply)(n, &line);
                (status, axum::Json(body)).into_response()
            },
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock provider");
        let base = format!("http://{}", listener.local_addr().unwrap());
        let state = Served {
            asked: Arc::clone(&asked),
            reply,
            delay,
        };
        tokio::spawn(async move {
            let _ = axum::serve(listener, app.with_state(state)).await;
        });
        (base, asked)
    }

    fn grants(lifetime_secs: u64) -> Reply {
        Arc::new(move |n, _| {
            (
                StatusCode::OK,
                serde_json::json!({
                    "access_token": format!("at-{n}"),
                    "expires_in": lifetime_secs,
                }),
            )
        })
    }

    fn baidu_config() -> BaiduDriverConfig {
        BaiduDriverConfig {
            app_key: "cid".to_string(),
            secret_key: SecretString::new("csecret"),
            refresh_token: SecretString::new("rt-0"),
            root_path: None,
            user_agent: None,
            chunk_size_bytes: None,
            concurrency: None,
        }
    }

    fn google_config() -> GDriveDriverConfig {
        GDriveDriverConfig {
            client_id: "cid".to_string(),
            client_secret: SecretString::new("csecret"),
            refresh_token: SecretString::new("rt-0"),
            root_folder_id: None,
        }
    }

    fn manager_with(endpoint: String, http: Client) -> TokenManager {
        TokenManager::new(
            TokenProvider::baidu(&baidu_config(), endpoint),
            baidu_config().refresh_token.clone(),
            http,
        )
    }

    fn google(endpoint: String, http: Client) -> TokenManager {
        TokenManager::new(
            TokenProvider::google(&google_config(), endpoint),
            google_config().refresh_token.clone(),
            http,
        )
    }

    fn requests(asked: &Asked) -> Vec<String> {
        asked
            .requests
            .lock()
            .unwrap()
            .iter()
            .map(|(line, _)| line.clone())
            .collect()
    }

    /// The path a mock was asked for, as `METHOD /path?query` says it.
    fn path_of(line: &str) -> &str {
        line.split(' ')
            .nth(1)
            .and_then(|asked| asked.split('?').next())
            .unwrap_or_default()
    }

    fn count(asked: &Asked) -> usize {
        asked.count.load(Ordering::SeqCst)
    }

    #[tokio::test]
    async fn a_check_asks_the_provider_and_says_whether_it_took_the_credentials() {
        let (base, asked) = provider(grants(3600), Duration::ZERO).await;
        let manager = manager_with(format!("{base}/token"), Client::new());

        // Taken: the token is in hand for whoever mounts the driver, and the control plane
        // is told.
        manager.check().await.unwrap();
        assert_eq!(count(&asked), 1);
        assert_eq!(manager.access_token().await.unwrap(), "at-1");
        assert_eq!(count(&asked), 1);
        assert_eq!(manager.credentials().state, CredentialState::Valid);

        // Refused: that is what the caller is told, in the provider's words.
        let (base, _) = provider(
            Arc::new(|_, _| {
                (
                    StatusCode::BAD_REQUEST,
                    serde_json::json!({
                        "error": "invalid_grant",
                        "error_description": "refresh token has been used",
                    }),
                )
            }),
            Duration::ZERO,
        )
        .await;
        let refused = manager_with(format!("{base}/token"), Client::new());
        let error = refused.check().await.expect_err("refused");
        assert!(matches!(
            &error,
            VfsError::CredentialExpired(said) if said == "refresh token has been used"
        ));
        assert_eq!(refused.credentials().state, CredentialState::Expired);

        // Not asked: a provider that cannot be reached says nothing of the credentials.
        let unreachable = manager_with(refused_address().await, Client::new());
        let error = unreachable.check().await.expect_err("not asked");
        assert!(matches!(error, VfsError::Backend(_)));
        assert_eq!(unreachable.credentials().state, CredentialState::Expiring);
    }

    #[tokio::test]
    async fn a_token_is_asked_for_once_and_handed_out_until_it_is_dropped() {
        let (base, asked) = provider(grants(3600), Duration::ZERO).await;
        let manager = manager_with(format!("{base}/token"), Client::new());

        assert_eq!(manager.access_token().await.unwrap(), "at-1");
        assert_eq!(manager.access_token().await.unwrap(), "at-1");
        assert_eq!(count(&asked), 1);
        // Baidu takes the grant in the query string.
        assert_eq!(
            requests(&asked)[0],
            "GET /token?grant_type=refresh_token&refresh_token=rt-0&client_id=cid&client_secret=csecret"
        );

        manager.invalidate().await;
        assert_eq!(manager.access_token().await.unwrap(), "at-2");
        assert_eq!(count(&asked), 2);
    }

    #[tokio::test]
    async fn a_short_lived_token_is_kept_for_three_quarters_of_its_life() {
        let (base, asked) = provider(grants(1), Duration::ZERO).await;
        let manager = manager_with(format!("{base}/token"), Client::new());

        assert_eq!(manager.access_token().await.unwrap(), "at-1");
        assert_eq!(manager.access_token().await.unwrap(), "at-1");
        // A second long, three quarters in, it is no longer handed out.
        tokio::time::sleep(Duration::from_millis(800)).await;
        assert_eq!(manager.access_token().await.unwrap(), "at-2");
        assert_eq!(count(&asked), 2);
    }

    #[tokio::test]
    async fn google_takes_the_grant_as_a_form() {
        let (base, asked) = provider(grants(3600), Duration::ZERO).await;
        let manager = google(format!("{base}/token"), Client::new());

        assert_eq!(manager.access_token().await.unwrap(), "at-1");
        assert_eq!(
            requests(&asked)[0],
            "POST /token grant_type=refresh_token&refresh_token=rt-0&client_id=cid&client_secret=csecret"
        );
    }

    #[tokio::test]
    async fn a_refused_refresh_token_is_told_from_a_provider_that_cannot_be_asked() {
        let (base, asked) = provider(
            Arc::new(|_, line: &str| {
                let path = path_of(line);
                match path {
                    "/refused" => (
                        StatusCode::BAD_REQUEST,
                        serde_json::json!({
                            "error": "invalid_grant",
                            "error_description": "the refresh token is not known",
                        }),
                    ),
                    "/said" => (
                        StatusCode::OK,
                        serde_json::json!({ "error": "expired_token" }),
                    ),
                    "/unauthorized" => (StatusCode::UNAUTHORIZED, serde_json::json!({})),
                    _ => (StatusCode::OK, serde_json::json!("not a grant")),
                }
            }),
            Duration::ZERO,
        )
        .await;
        let http = Client::new();

        // Refused: the drive's credentials are what expired, in so many words.
        for (path, said) in [
            (
                "/refused",
                "drive credentials expired: the refresh token is not known",
            ),
            (
                "/unauthorized",
                "drive credentials expired: google OAuth refresh token expired",
            ),
        ] {
            let error = google(format!("{base}{path}"), http.clone())
                .access_token()
                .await
                .expect_err("refused");
            assert!(matches!(error, VfsError::CredentialExpired(_)), "{error}");
            assert_eq!(error.to_string(), said);
        }
        let said = TokenManager::new(
            TokenProvider::baidu(&baidu_config(), format!("{base}/said")),
            baidu_config().refresh_token.clone(),
            http.clone(),
        )
        .access_token()
        .await
        .expect_err("refused");
        assert_eq!(
            said.to_string(),
            "drive credentials expired: baidu OAuth refresh token expired"
        );

        // Not a refusal: the provider is out of reach or out of sorts, and will be asked again.
        let broken = google(format!("{base}/broken"), http.clone())
            .access_token()
            .await
            .expect_err("not a grant");
        assert!(matches!(broken, VfsError::Backend(_)), "{broken}");
        assert!(broken.to_string().contains("no access token"), "{broken}");

        let offline = google(refused_address().await, http)
            .access_token()
            .await
            .expect_err("nothing answers");
        assert!(matches!(offline, VfsError::Backend(_)), "{offline}");
        // The address of the provider, and with it the grant in the query string, is not said.
        assert!(offline
            .to_string()
            .starts_with("storage backend error: google oauth request failed"));
        assert!(!offline.to_string().contains("127.0.0.1"), "{offline}");
        assert!(count(&asked) >= 4);
    }

    #[derive(Default)]
    struct Sink(StdMutex<Vec<(String, SecretString)>>);

    impl CredentialSink for Sink {
        fn rotated(&self, field: &str, value: SecretString) {
            self.0.lock().unwrap().push((field.to_owned(), value));
        }
    }

    #[tokio::test]
    async fn what_the_provider_rotates_is_used_from_then_on_and_handed_to_the_sink() {
        let (base, asked) = provider(
            Arc::new(|n, _| {
                (
                    StatusCode::OK,
                    serde_json::json!({
                        "access_token": format!("at-{n}"),
                        "expires_in": 3600,
                        "refresh_token": format!("rt-{n}"),
                    }),
                )
            }),
            Duration::ZERO,
        )
        .await;
        let manager = manager_with(format!("{base}/token"), Client::new());
        let sink = Arc::new(Sink::default());
        manager.set_sink(Arc::clone(&sink) as Arc<dyn CredentialSink>);

        assert_eq!(manager.access_token().await.unwrap(), "at-1");
        manager.invalidate().await;
        assert_eq!(manager.access_token().await.unwrap(), "at-2");

        // The second request carried what the first one rotated to.
        let requests = requests(&asked);
        assert!(requests[0].contains("refresh_token=rt-0&"), "{requests:?}");
        assert!(requests[1].contains("refresh_token=rt-1&"), "{requests:?}");
        let handed = sink.0.lock().unwrap();
        assert_eq!(
            handed
                .iter()
                .map(|(field, value)| (field.as_str(), value.expose_secret()))
                .collect::<Vec<_>>(),
            [("refresh_token", "rt-1"), ("refresh_token", "rt-2")]
        );
    }

    #[tokio::test]
    async fn a_call_the_drive_refused_the_token_for_is_made_again_with_a_new_one() {
        let (base, asked) = provider(grants(3600), Duration::ZERO).await;
        let manager = manager_with(format!("{base}/token"), Client::new());
        // "The drive" takes the second token it is shown and refuses the first.
        let shown = StdMutex::new(Vec::new());

        let answer = manager
            .authorized(|| {
                let shown = &shown;
                let manager = &manager;
                async move {
                    let token = manager.access_token().await?;
                    shown.lock().unwrap().push(token.clone());
                    if token == "at-1" {
                        return Err(VfsError::CredentialExpired("baidu errno 110".to_string()));
                    }
                    Ok(token)
                }
            })
            .await
            .expect("the caller never sees the refusal");

        assert_eq!(answer, "at-2");
        assert_eq!(*shown.lock().unwrap(), ["at-1", "at-2"]);
        assert_eq!(count(&asked), 2);
    }

    #[tokio::test]
    async fn when_the_provider_refuses_to_renew_the_call_is_not_made_again() {
        let refusing = Arc::new(|_, line: &str| {
            let path = path_of(line);
            if path == "/refused" {
                (
                    StatusCode::BAD_REQUEST,
                    serde_json::json!({ "error": "invalid_grant", "error_description": "no more" }),
                )
            } else {
                (
                    StatusCode::OK,
                    serde_json::json!({ "access_token": "fresh", "expires_in": 3600 }),
                )
            }
        });
        let (base, asked) = provider(refusing, Duration::ZERO).await;
        let http = Client::new();
        let calls = AtomicUsize::new(0);

        // Nothing was ever granted: one call, which asks the provider once.
        let manager = manager_with(format!("{base}/refused"), http.clone());
        let error = manager
            .authorized(|| {
                let calls = &calls;
                let manager = &manager;
                async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    manager.access_token().await
                }
            })
            .await
            .expect_err("refused");
        assert!(
            matches!(&error, VfsError::CredentialExpired(refused) if refused == "no more"),
            "{error}"
        );
        assert_eq!((calls.load(Ordering::SeqCst), count(&asked)), (1, 1));

        // A token was granted before, the drive refused it, and the provider refuses to renew:
        // two calls, and the provider asked once more.
        calls.store(0, Ordering::SeqCst);
        let manager = manager_with(format!("{base}/refused"), http);
        manager.seed("stale", 3600).await;
        let error = manager
            .authorized::<String, _, _>(|| {
                let calls = &calls;
                let manager = &manager;
                async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    manager.access_token().await.map(|_| ())?;
                    Err(VfsError::CredentialExpired("baidu errno 110".to_string()))
                }
            })
            .await
            .expect_err("refused");
        assert!(
            matches!(&error, VfsError::CredentialExpired(refused) if refused == "no more"),
            "{error}"
        );
        assert_eq!((calls.load(Ordering::SeqCst), count(&asked)), (2, 2));
    }

    #[tokio::test]
    async fn renewals_go_one_at_a_time() {
        let (base, asked) = provider(grants(3600), Duration::from_millis(150)).await;
        let manager = Arc::new(manager_with(format!("{base}/token"), Client::new()));

        let mut askers = Vec::new();
        for _ in 0..6 {
            let manager = Arc::clone(&manager);
            askers.push(tokio::spawn(async move {
                manager.access_token().await.unwrap()
            }));
        }
        let mut tokens = Vec::new();
        for asker in askers {
            tokens.push(asker.await.unwrap());
        }

        // Whoever waited found the token the one before it obtained.
        assert_eq!(count(&asked), 1);
        assert!(tokens.iter().all(|token| token == "at-1"), "{tokens:?}");
    }

    /// Waits until the provider was asked `n` times, and says whether it ever was.
    async fn asked_by(asked: &Asked, n: usize) -> bool {
        for _ in 0..200 {
            if count(asked) >= n {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        false
    }

    /// Waits and says whether the provider was asked again meanwhile.
    async fn asked_again(asked: &Asked, for_: Duration) -> bool {
        let before = count(asked);
        tokio::time::sleep(for_).await;
        count(asked) != before
    }

    #[tokio::test]
    async fn a_started_manager_renews_ahead_of_time_and_stops_with_the_manager() {
        // Three quarters of a one-second token: every 0.75 seconds.
        let (base, asked) = provider(grants(1), Duration::ZERO).await;
        let manager = manager_with(format!("{base}/token"), Client::new());

        // With a token in hand, the first renewal waits for three quarters of its life.
        manager.seed("seeded", 1).await;
        let started = Instant::now();
        manager.renew_ahead();
        assert!(asked_by(&asked, 1).await, "renewed ahead of time");
        let first = asked.requests.lock().unwrap()[0].1;
        assert!(
            first.duration_since(started) >= Duration::from_millis(600),
            "renewed at once"
        );

        // Then it goes on, with nothing asking for a token.
        assert!(asked_by(&asked, 3).await, "renewed again ahead of time");
        drop(manager);
        assert!(!asked_again(&asked, Duration::from_millis(1200)).await);
    }

    #[tokio::test]
    async fn a_started_manager_with_no_token_asks_at_once_and_an_unstarted_one_never_does() {
        let (base, asked) = provider(grants(3600), Duration::ZERO).await;
        let started = manager_with(format!("{base}/token"), Client::new());
        started.renew_ahead();
        assert!(asked_by(&asked, 1).await, "the first token is got at once");

        let (base, asked) = provider(grants(3600), Duration::ZERO).await;
        let _unstarted = manager_with(format!("{base}/token"), Client::new());
        assert!(!asked_again(&asked, Duration::from_millis(300)).await);
    }

    #[tokio::test]
    async fn a_failed_renewal_is_tried_again_after_a_wait_and_a_refusal_is_not() {
        let (base, asked) = provider(
            Arc::new(|n, line: &str| {
                let path = path_of(line);
                match (path, n) {
                    ("/broken", 1) => (StatusCode::SERVICE_UNAVAILABLE, serde_json::json!({})),
                    ("/refused", _) => (
                        StatusCode::BAD_REQUEST,
                        serde_json::json!({ "error": "invalid_grant" }),
                    ),
                    _ => (
                        StatusCode::OK,
                        serde_json::json!({ "access_token": format!("at-{n}"), "expires_in": 3600 }),
                    ),
                }
            }),
            Duration::ZERO,
        )
        .await;

        // The first renewal fails: the next one comes after a wait, and gets through.
        let manager = manager_with(format!("{base}/broken"), Client::new());
        manager.renew_ahead();
        assert!(asked_by(&asked, 2).await, "tried again");
        let waited = {
            let times = asked.requests.lock().unwrap();
            times[1].1.duration_since(times[0].1)
        };
        assert!(waited >= FIRST_RETRY, "tried again before the wait");

        // The provider refuses the refresh token: it is not asked again.
        let (base, refused) = provider(
            Arc::new(|_, line: &str| {
                let path = path_of(line);
                if path == "/refused" {
                    (
                        StatusCode::BAD_REQUEST,
                        serde_json::json!({ "error": "invalid_grant" }),
                    )
                } else {
                    (StatusCode::OK, serde_json::json!({}))
                }
            }),
            Duration::ZERO,
        )
        .await;
        let manager = manager_with(format!("{base}/refused"), Client::new());
        manager.renew_ahead();
        assert!(asked_by(&refused, 1).await, "asked once");
        assert!(
            !asked_again(&refused, FIRST_RETRY.saturating_mul(2)).await,
            "asked again after a refusal"
        );
    }

    #[tokio::test]
    async fn what_is_told_of_the_credentials_follows_the_renewals() {
        // Nothing asked yet.
        let (base, _) = provider(grants(3600), Duration::ZERO).await;
        let manager = manager_with(format!("{base}/token"), Client::new());
        assert_eq!(manager.credentials(), CredentialStatus::UNKNOWN);

        // Granted: valid until the token runs out, as the wall clock tells it.
        let before = SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        manager.access_token().await.unwrap();
        let told = manager.credentials();
        assert_eq!(told.state, CredentialState::Valid);
        assert_eq!(told.reason, None);
        let runs_out_in = told.expires_at_ms.unwrap() - before;
        assert!(
            (3_500..=3_660_000).contains(&runs_out_in),
            "{runs_out_in} ms"
        );

        // Refused: expired, in the provider's words.
        let (refusing, _) = provider(
            Arc::new(|_, _| {
                (
                    StatusCode::BAD_REQUEST,
                    serde_json::json!({ "error": "invalid_grant", "error_description": "no more" }),
                )
            }),
            Duration::ZERO,
        )
        .await;
        let manager = manager_with(refusing, Client::new());
        assert!(manager.access_token().await.is_err());
        assert_eq!(
            manager.credentials(),
            CredentialStatus {
                state: CredentialState::Expired,
                reason: Some("no more".to_string()),
                expires_at_ms: None,
            }
        );

        // Out of sorts while the token in hand runs out: expiring, until it answers again.
        let out_of_sorts = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let answer = {
            let out_of_sorts = Arc::clone(&out_of_sorts);
            Arc::new(move |n, _: &str| {
                if out_of_sorts.load(Ordering::SeqCst) {
                    return (StatusCode::SERVICE_UNAVAILABLE, serde_json::json!({}));
                }
                (
                    StatusCode::OK,
                    serde_json::json!({ "access_token": format!("at-{n}"), "expires_in": 1 }),
                )
            })
        };
        let (base, _) = provider(answer, Duration::ZERO).await;
        let manager = manager_with(format!("{base}/token"), Client::new());
        manager.access_token().await.unwrap();
        let runs_out_at = manager.credentials().expires_at_ms;
        assert!(runs_out_at.is_some());
        out_of_sorts.store(true, Ordering::SeqCst);

        // The token runs out, and renewing it fails: when it runs out is still told.
        tokio::time::sleep(Duration::from_millis(800)).await;
        assert!(manager.access_token().await.is_err());
        let told = manager.credentials();
        assert_eq!(told.state, CredentialState::Expiring);
        assert!(
            told.reason
                .as_deref()
                .is_some_and(|why| why.contains("HTTP 503")),
            "{told:?}"
        );
        assert_eq!(told.expires_at_ms, runs_out_at);

        // The drive refused it on top, so it is dropped: nothing is in hand to run out.
        manager.invalidate().await;
        assert!(manager.access_token().await.is_err());
        let told = manager.credentials();
        assert_eq!(told.state, CredentialState::Expiring);
        assert_eq!(told.expires_at_ms, None);

        // Answering again: valid once more.
        out_of_sorts.store(false, Ordering::SeqCst);
        manager.access_token().await.unwrap();
        assert_eq!(manager.credentials().state, CredentialState::Valid);
    }

    #[tokio::test]
    async fn a_read_is_sent_again_while_the_drive_is_too_busy() {
        let (base, asked) = provider(
            Arc::new(|n, line: &str| {
                let path = path_of(line);
                match (path, n) {
                    ("/flaky", 1 | 2) => (StatusCode::SERVICE_UNAVAILABLE, serde_json::json!({})),
                    ("/limited", 1) => (StatusCode::TOO_MANY_REQUESTS, serde_json::json!({})),
                    ("/down", _) => (StatusCode::BAD_GATEWAY, serde_json::json!({})),
                    ("/missing", _) => (StatusCode::NOT_FOUND, serde_json::json!({})),
                    _ => (StatusCode::OK, serde_json::json!({ "answered": true })),
                }
            }),
            Duration::ZERO,
        )
        .await;
        let http = Client::new();
        let how_many = |path: &str| {
            requests(&asked)
                .iter()
                .filter(|line| {
                    line.contains(&format!(" {path}?")) || line.ends_with(&format!(" {path}"))
                })
                .count()
        };

        // Twice too busy, then answered.
        let response = send_again(http.get(format!("{base}/flaky")), "baidu list")
            .await
            .expect("sent");
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(how_many("/flaky"), 3);

        // The last answer of a drive that stays too busy is the caller's to name.
        let response = send_again(http.get(format!("{base}/down")), "baidu list")
            .await
            .expect("sent");
        assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
        assert_eq!(how_many("/down"), READ_TRIES);

        // A refusal that is about the request says not to send it again.
        let response = send_again(http.get(format!("{base}/missing")), "baidu list")
            .await
            .expect("sent");
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        assert_eq!(how_many("/missing"), 1);

        // Nothing answers: said without the address, as often as it was tried.
        let error = send_again(http.get(refused_address().await), "baidu list")
            .await
            .expect_err("nothing answers");
        assert!(matches!(error, VfsError::Backend(_)), "{error}");
        assert!(
            error
                .to_string()
                .starts_with("storage backend error: baidu list failed"),
            "{error}"
        );
        assert!(!error.to_string().contains("127.0.0.1"), "{error}");
    }

    #[tokio::test]
    async fn proactive_renewal_of_long_lived_token_runs_once_at_three_quarters_without_spinning() {
        tokio::time::pause();
        let (base, asked) = provider(grants(3600), Duration::ZERO).await;
        let manager = manager_with(format!("{base}/token"), Client::new());
        manager.seed("seeded", 3600).await;
        manager.renew_ahead();
        tokio::task::yield_now().await;
        assert_eq!(count(&asked), 0);

        // Before 3/4 life (2700s): not renewed yet.
        tokio::time::advance(Duration::from_secs(2690)).await;
        tokio::task::yield_now().await;
        assert_eq!(count(&asked), 0);

        // At 3/4 life (2700s): renewed exactly once, even though MARGIN is only 60s.
        tokio::time::advance(Duration::from_secs(15)).await;
        for _ in 0..100 {
            tokio::task::yield_now().await;
            if count(&asked) >= 1 {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(count(&asked), 1);

        // Advance past the old token's 3540s MARGIN boundary (before the new token's 3/4 mark):
        // must NOT spin or renew again.
        tokio::time::advance(Duration::from_secs(900)).await;
        for _ in 0..10 {
            tokio::task::yield_now().await;
            std::thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(count(&asked), 1);
    }

    #[tokio::test]
    async fn refused_refresh_token_and_invalid_client_short_circuit_foreground_calls() {
        let (base, asked) = provider(
            Arc::new(|_, line: &str| {
                if path_of(line) == "/invalid_client" {
                    (
                        StatusCode::BAD_REQUEST,
                        serde_json::json!({
                            "error": "invalid_client",
                            "error_description": "bad client secret",
                        }),
                    )
                } else {
                    (
                        StatusCode::BAD_REQUEST,
                        serde_json::json!({
                            "error": "invalid_grant",
                            "error_description": "revoked",
                        }),
                    )
                }
            }),
            Duration::ZERO,
        )
        .await;

        let manager = manager_with(format!("{base}/refused"), Client::new());
        assert!(matches!(
            manager.access_token().await,
            Err(VfsError::CredentialExpired(_))
        ));
        // Second foreground request must short-circuit without contacting the provider again.
        assert!(matches!(
            manager.access_token().await,
            Err(VfsError::CredentialExpired(_))
        ));
        assert_eq!(count(&asked), 1);

        // HTTP 400 `invalid_client` is classified as CredentialExpired.
        let bad_client = manager_with(format!("{base}/invalid_client"), Client::new());
        assert!(matches!(
            bad_client.check().await,
            Err(VfsError::CredentialExpired(msg)) if msg == "bad client secret"
        ));
    }
}
