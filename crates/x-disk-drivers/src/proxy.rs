use std::fmt;
use std::time::Duration;

use reqwest::{Client, NoProxy, Proxy};
use x_disk_spec::{ProxyProfile, VfsError, VfsResult};

const HTTP_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const HTTP_READ_TIMEOUT: Duration = Duration::from_secs(60);

/// Builds a `reqwest::Client` configured with an optional HTTP, HTTPS, SOCKS5, or SOCKS5h proxy.
pub fn build_http_client(proxy: Option<&ProxyProfile>) -> VfsResult<Client> {
    let builder = Client::builder()
        .connect_timeout(HTTP_CONNECT_TIMEOUT)
        .read_timeout(HTTP_READ_TIMEOUT);

    let Some(profile) = proxy else {
        return builder
            .build()
            .map_err(|err| VfsError::Internal(format!("failed to build HTTP client: {err}")));
    };
    profile.validate()?;

    let mut req_proxy = Proxy::all(profile.endpoint())
        .map_err(|err| VfsError::InvalidPath(format!("invalid proxy '{}': {err}", profile.id)))?;

    if let Some(username) = profile
        .username
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let password = profile
            .password
            .as_ref()
            .map(|p| p.expose_secret())
            .unwrap_or("");
        req_proxy = req_proxy.basic_auth(username, password);
    }

    if let Some(no_proxy) = profile
        .no_proxy
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        req_proxy = req_proxy.no_proxy(NoProxy::from_string(no_proxy));
    }

    builder
        .proxy(req_proxy)
        .build()
        .map_err(|err| VfsError::Internal(format!("failed to build proxied HTTP client: {err}")))
}

/// Says a request failed without saying where it was sent. The request library's own text
/// names the address, and with most clouds that address carries the credential.
pub(crate) fn request_failed(what: impl fmt::Display, err: reqwest::Error) -> VfsError {
    VfsError::Backend(format!("{what}: {}", request_failure(err)))
}

/// The request library's account of a failed request and of each error behind it, without the
/// address of the request.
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

#[cfg(test)]
mod tests {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use x_disk_spec::{ProxyProtocol, SecretString};

    use super::*;

    #[test]
    fn build_http_client_supports_http_https_socks5_and_socks5h() {
        for protocol in [
            ProxyProtocol::Http,
            ProxyProtocol::Https,
            ProxyProtocol::Socks5,
            ProxyProtocol::Socks5h,
        ] {
            let profile = ProxyProfile {
                id: format!("p-{protocol:?}").to_lowercase(),
                name: "Test".to_string(),
                protocol,
                host: "127.0.0.1".to_string(),
                port: 1080,
                username: Some("user".to_string()),
                password: Some(SecretString::new("pass")),
                no_proxy: Some("localhost,127.0.0.1".to_string()),
                description: None,
                updated_at_ms: 0,
            };
            let client = build_http_client(Some(&profile));
            assert!(client.is_ok(), "failed for protocol {protocol:?}");
        }
    }

    /// A port nobody listens on: a request to it is refused before it leaves the machine.
    async fn refused_port() -> u16 {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        listener.local_addr().unwrap().port()
    }

    #[tokio::test]
    async fn request_failure_names_the_causes_but_not_the_address() {
        const SECRET: &str = "SENTINEL-SECRET-7f3a";
        let port = refused_port().await;
        let client = Client::new();

        // Answers `/plain` with a body that is not JSON and `/short` with less body than it
        // announces.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let server = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = [0u8; 2048];
                    let _ = socket.read(&mut buf).await;
                    let body = match buf.starts_with(b"GET /short") {
                        true => &b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\nConnection: close\r\n\r\nnot json"[..],
                        false => &b"HTTP/1.1 200 OK\r\nContent-Length: 8\r\nConnection: close\r\n\r\nnot json"[..],
                    };
                    let _ = socket.write_all(body).await;
                });
            }
        });

        let mut failures = vec![
            (
                "connection refused",
                client
                    .get(format!(
                        "http://127.0.0.1:{port}/rest/2.0/xpan/file?access_token=SENTINEL-TOKEN&client_secret={SECRET}"
                    ))
                    .send()
                    .await
                    .unwrap_err(),
            ),
            (
                "credential in the userinfo",
                client
                    .get(format!("http://user:{SECRET}@127.0.0.1:{port}/"))
                    .send()
                    .await
                    .unwrap_err(),
            ),
            (
                "address cannot be parsed",
                client
                    .get(format!("http://user:{SECRET}@not a host/"))
                    .send()
                    .await
                    .unwrap_err(),
            ),
        ];
        let response = client.get(format!("{server}/plain")).send().await.unwrap();
        failures.push((
            "body is not JSON",
            response.json::<serde_json::Value>().await.unwrap_err(),
        ));
        let response = client.get(format!("{server}/short")).send().await.unwrap();
        failures.push(("body ends early", response.bytes().await.unwrap_err()));

        let (what, err) = failures.remove(0);
        let VfsError::Backend(text) = request_failed("baidu list failed", err) else {
            panic!("{what} is not a backend error");
        };
        let expected_refusal =
            std::io::Error::from(std::io::ErrorKind::ConnectionRefused).to_string();
        assert!(
            text.starts_with("baidu list failed: error sending request: "),
            "{what}: {text}"
        );
        assert!(
            text.ends_with(&expected_refusal)
                || text.to_ascii_lowercase().contains("connection refused")
                // 本地化的 Windows 把拒绝连接说成系统消息，只能认它的错误码（WSAECONNREFUSED）。
                || text.contains("os error 10061"),
            "{what}: {text}"
        );
        assert!(!text.contains("SENTINEL"), "{what}: {text}");
        assert!(!text.contains("127.0.0.1"), "{what}: {text}");

        assert_eq!(failures.len(), 4);
        for (what, err) in failures {
            let text = request_failure(err);
            eprintln!("{what}: {text}");
            assert!(!text.contains("SENTINEL"), "{what}: {text}");
            assert!(!text.contains("127.0.0.1"), "{what}: {text}");
            assert!(text.contains(": "), "{what} lost its causes: {text}");
        }
    }

    #[tokio::test]
    async fn build_http_client_routes_http_requests_through_configured_proxy() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server_task = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 2048];
            let n = socket.read(&mut buf).await.unwrap();
            let req_text = String::from_utf8_lossy(&buf[..n]).to_string();
            let body = "proxied-ok";
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            socket.write_all(resp.as_bytes()).await.unwrap();
            req_text
        });

        let profile = ProxyProfile {
            id: "loopback-http".to_string(),
            name: "Loopback Proxy".to_string(),
            protocol: ProxyProtocol::Http,
            host: "127.0.0.1".to_string(),
            port: addr.port(),
            username: Some("alice".to_string()),
            password: Some(SecretString::new("pw")),
            no_proxy: None,
            description: None,
            updated_at_ms: 0,
        };
        let client = build_http_client(Some(&profile)).unwrap();
        let resp = client
            .get("http://example.invalid/ping")
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        assert_eq!(resp.text().await.unwrap(), "proxied-ok");

        let captured = server_task.await.unwrap();
        assert!(captured.contains("http://example.invalid/ping"));
        assert!(captured
            .to_lowercase()
            .contains("proxy-authorization: basic"));
    }
}
