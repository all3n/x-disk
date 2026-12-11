//! The control plane of a running server, as the command line talks to it.

use std::fmt;

use reqwest::{Client, Method, RequestBuilder, StatusCode};
use serde::de::DeserializeOwned;
use x_disk_spec::{ApiError, MountInfo};

use crate::ClientOpts;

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
    /// The server's answer broke off before it was complete.
    #[error("failed to read server response: {0}")]
    Read(String),
    /// The server answered, but not with a status the caller was waiting for.
    #[error(transparent)]
    Refused(#[from] Refused),
    /// The answer has the status the caller waited for, but does not say what it should.
    #[error("invalid JSON from server: {0}")]
    Decode(String),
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

/// The control plane of the server at the address and with the token of a `ClientOpts`, for
/// callers that read the answers themselves.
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

    fn call(&self, method: Method, path_and_query: &str) -> RequestBuilder {
        build_request(&self.http, &self.opts, method, path_and_query)
    }

    pub(crate) async fn create_mount(
        &self,
        mount: &MountSpec<'_>,
    ) -> Result<MountInfo, ClientError> {
        let request = self
            .call(Method::POST, "/api/v1/mounts")
            .json(&mount.body());
        read_json(request, &[StatusCode::CREATED]).await
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use x_disk_api::{api_router, ApiState, SystemMonitor};
    use x_disk_core::{VfsPath, VfsService};
    use x_disk_drivers::{
        builtin_driver_schema_descriptors, create_memory_driver, BuiltinDriverFactory,
    };
    use x_disk_spec::{BuildInfo, DriverConfig, SecretString};

    use super::*;

    const TOKEN: &str = "SENTINEL-7f3a-TOKEN";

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
        let base = server().await;
        let client = ApiClient::new(&ClientOpts {
            server: base.clone(),
            token: Some(TOKEN.to_string()),
        });

        let config: DriverConfig = serde_json::from_value(serde_json::json!({
            "kind": "memory",
            "readonly": false,
        }))
        .unwrap();
        let added = client
            .create_mount(&MountSpec {
                mount_path: "/scratch",
                driver_id: Some("scratch-memory"),
                proxy_id: None,
                config: config.to_unredacted_json(),
            })
            .await
            .unwrap();
        assert_eq!(
            (added.mount_path.as_str(), added.driver_id.as_str()),
            ("/scratch", "scratch-memory")
        );

        let error = client
            .create_mount(&MountSpec {
                mount_path: "/scratch",
                driver_id: None,
                proxy_id: None,
                config: config.to_unredacted_json(),
            })
            .await
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            "server returned HTTP 409 Conflict [VFS_ALREADY_EXISTS]: entry already exists: /scratch"
        );

        // The gateway's own check is told apart by the status: the caller has to present its
        // token, and no drive has to be authorized again.
        let refused = ApiClient::new(&ClientOpts {
            server: base,
            token: Some("SENTINEL-WRONG".to_string()),
        })
        .create_mount(&MountSpec {
            mount_path: "/other",
            driver_id: None,
            proxy_id: None,
            config: config.to_unredacted_json(),
        })
        .await
        .unwrap_err();
        assert!(
            matches!(
                &refused,
                ClientError::Refused(Refused {
                    status: StatusCode::UNAUTHORIZED,
                    code: Some(code),
                    ..
                }) if code == "VFS_AUTH_EXPIRED"
            ),
            "{refused}"
        );
    }

    /// A server with one drive, on a port of its own.
    async fn server() -> String {
        let vfs = Arc::new(VfsService::new());
        vfs.mount(
            VfsPath::parse("/demo").unwrap(),
            create_memory_driver("demo-memory", false),
        )
        .unwrap();
        let state = ApiState {
            vfs,
            driver_schemas: builtin_driver_schema_descriptors(),
            driver_factory: Some(Arc::new(BuiltinDriverFactory)),
            secret_store: None,
            api_token: Some(SecretString::new(TOKEN)),
            local_mount: None,
            system: SystemMonitor::start(BuildInfo::default()),
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, api_router(state)).await.unwrap() });
        base
    }
}
