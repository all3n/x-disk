use reqwest::{Client, NoProxy, Proxy};
use x_disk_spec::{ProxyProfile, VfsError, VfsResult};

/// Builds a `reqwest::Client` configured with an optional HTTP, HTTPS, SOCKS5, or SOCKS5h proxy.
pub fn build_http_client(proxy: Option<&ProxyProfile>) -> VfsResult<Client> {
    let Some(profile) = proxy else {
        return Ok(Client::new());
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

    Client::builder()
        .proxy(req_proxy)
        .build()
        .map_err(|err| VfsError::Internal(format!("failed to build proxied HTTP client: {err}")))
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
