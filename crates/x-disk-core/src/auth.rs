//! Access control shared by every protocol entry point (control plane, WebDAV, ...).
//!
//! The gateway has a single caller credential: the API token configured by the operator.
//! Callers present it as a Bearer token, as the password of Basic authentication (WebDAV
//! clients) or as the session cookie the console obtains at login. Without a configured
//! token the gateway is open.

use base64::Engine;
use http::header::{self, HeaderMap, HeaderValue};
use sha2::{Digest, Sha256};
use x_disk_spec::SecretString;

/// Name of the HttpOnly cookie the console logs in with.
pub const SESSION_COOKIE_NAME: &str = "x_disk_session";
/// Lifetime of the console session cookie, in seconds.
pub const SESSION_MAX_AGE_SECS: u64 = 30 * 24 * 60 * 60;

/// How a caller proved its identity.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthMethod {
    /// `Authorization: Bearer <token>`.
    Bearer,
    /// `Authorization: Basic <user>:<token>`; the user name is ignored.
    Basic,
    /// The `HttpOnly` cookie issued by the control-plane login.
    SessionCookie,
}

impl AuthMethod {
    /// Identifier reported by `GET /api/v1/auth/status`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Bearer => "bearer",
            Self::Basic => "basic",
            Self::SessionCookie => "cookie",
        }
    }
}

/// Outcome of checking one request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AuthStatus {
    /// Whether the gateway expects credentials at all.
    pub required: bool,
    /// Whether this request carried valid credentials.
    pub authenticated: bool,
    /// How the request authenticated; `None` when the gateway is open or the request did not.
    pub method: Option<AuthMethod>,
}

/// The request carried no valid credential while the gateway requires one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Unauthenticated;

impl std::fmt::Display for Unauthenticated {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("missing or invalid bearer token, basic password or session cookie")
    }
}

/// Checks requests against the gateway token. The default value is the open gateway.
#[derive(Debug, Clone, Default)]
pub struct GatewayAuth {
    token: Option<SecretString>,
}

impl GatewayAuth {
    /// Wraps the configured token; `None` leaves the gateway open.
    pub fn new(token: Option<SecretString>) -> Self {
        Self { token }
    }

    /// Whether requests have to carry credentials.
    pub fn is_required(&self) -> bool {
        self.token.is_some()
    }

    /// Value of the session cookie handed to the console at login: a hash of the token, so the
    /// cookie never carries the credential itself.
    pub fn session_cookie_value(&self) -> Option<String> {
        let token = self.token.as_ref()?;
        let mut hasher = Sha256::new();
        hasher.update(b"x-disk-session-v1:");
        hasher.update(token.expose_secret().as_bytes());
        Some(hex::encode(hasher.finalize()))
    }

    /// The `Set-Cookie` header that establishes a console session.
    pub fn session_cookie(&self) -> Option<HeaderValue> {
        let value = self.session_cookie_value()?;
        format!("{SESSION_COOKIE_NAME}={value}; Path=/; HttpOnly; SameSite=Lax; Max-Age={SESSION_MAX_AGE_SECS}")
            .parse()
            .ok()
    }

    /// Whether `candidate` is the configured token. Always `false` on an open gateway, which has
    /// no token to log in with.
    pub fn verifies(&self, candidate: &str) -> bool {
        self.token.as_ref().is_some_and(|token| {
            constant_time_eq(candidate.as_bytes(), token.expose_secret().as_bytes())
        })
    }

    /// Describes how `headers` authenticate without failing.
    pub fn inspect(&self, headers: &HeaderMap) -> AuthStatus {
        let Some(token) = &self.token else {
            return AuthStatus {
                required: false,
                authenticated: true,
                method: None,
            };
        };
        let denied = AuthStatus {
            required: true,
            authenticated: false,
            method: None,
        };
        let matched = |method| AuthStatus {
            required: true,
            authenticated: true,
            method: Some(method),
        };

        let expected = token.expose_secret().as_bytes();
        if let Some((scheme, credential)) = authorization_scheme_and_value(headers) {
            if scheme.eq_ignore_ascii_case("bearer") {
                return if constant_time_eq(credential.as_bytes(), expected) {
                    matched(AuthMethod::Bearer)
                } else {
                    denied
                };
            }
            if scheme.eq_ignore_ascii_case("basic") {
                return match basic_password(credential) {
                    Some(password) if constant_time_eq(password.as_bytes(), expected) => {
                        matched(AuthMethod::Basic)
                    }
                    _ => denied,
                };
            }
        }
        if let Some(cookie) = cookie_value(headers, SESSION_COOKIE_NAME) {
            let expected_cookie = self.session_cookie_value().unwrap_or_default();
            return if constant_time_eq(cookie.as_bytes(), expected_cookie.as_bytes()) {
                matched(AuthMethod::SessionCookie)
            } else {
                denied
            };
        }
        denied
    }

    /// Describes how `headers` authenticate, or reports an unauthenticated request. An open
    /// gateway accepts every request.
    pub fn authorize(&self, headers: &HeaderMap) -> Result<AuthStatus, Unauthenticated> {
        let status = self.inspect(headers);
        if status.authenticated {
            Ok(status)
        } else {
            Err(Unauthenticated)
        }
    }
}

/// Splits an `Authorization` header into its scheme and the remainder.
fn authorization_scheme_and_value(headers: &HeaderMap) -> Option<(&str, &str)> {
    headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().split_once(' '))
        .map(|(scheme, credential)| (scheme, credential.trim()))
}

/// Password part of a Basic credential; the user name is not significant.
fn basic_password(credential: &str) -> Option<String> {
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(credential)
        .ok()?;
    let text = String::from_utf8(decoded).ok()?;
    let (_user, password) = text.split_once(':')?;
    Some(password.to_string())
}

fn cookie_value<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get_all(header::COOKIE).iter().find_map(|raw| {
        let header_str = raw.to_str().ok()?;
        header_str.split(';').find_map(|pair| {
            let (key, value) = pair.trim().split_once('=')?;
            (key.trim() == name).then(|| value.trim())
        })
    })
}

/// Equality check whose time does not depend on where the two values differ.
fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len()
        && a.iter()
            .zip(b.iter())
            .fold(0u8, |acc, (x, y)| acc | (x ^ y))
            == 0
}

/// The `WWW-Authenticate` challenge sent with every WebDAV `401`, offering the schemes WebDAV
/// clients understand.
pub fn www_authenticate() -> HeaderValue {
    HeaderValue::from_static("Basic realm=\"x-disk\", charset=\"UTF-8\", Bearer realm=\"x-disk\"")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn token() -> GatewayAuth {
        GatewayAuth::new(Some(SecretString::new("s3cret-token")))
    }

    fn headers(pairs: &[(&'static str, &str)]) -> HeaderMap {
        let mut headers = HeaderMap::new();
        for (name, value) in pairs {
            headers.insert(
                http::HeaderName::from_static(name),
                value.parse().expect("valid header value"),
            );
        }
        headers
    }

    fn basic(user: &str, password: &str) -> String {
        format!(
            "Basic {}",
            base64::engine::general_purpose::STANDARD.encode(format!("{user}:{password}"))
        )
    }

    fn method_of(auth: &GatewayAuth, headers: &HeaderMap) -> Option<AuthMethod> {
        auth.authorize(headers)
            .ok()
            .and_then(|status| status.method)
    }

    #[test]
    fn open_gateway_accepts_anything() {
        let auth = GatewayAuth::default();
        assert!(!auth.is_required());
        assert_eq!(auth.session_cookie_value(), None);
        assert_eq!(
            auth.authorize(&HeaderMap::new()).ok(),
            Some(AuthStatus {
                required: false,
                authenticated: true,
                method: None
            })
        );
    }

    #[test]
    fn every_accepted_credential_form_authenticates() {
        let auth = token();
        assert!(auth.is_required());
        let cookie = auth.session_cookie_value().expect("cookie value");

        let bearer = headers(&[("authorization", "Bearer s3cret-token")]);
        assert_eq!(method_of(&auth, &bearer), Some(AuthMethod::Bearer));
        // Scheme names and surrounding whitespace are case-insensitive per RFC 9110.
        let lowercase = headers(&[("authorization", "bearer   s3cret-token ")]);
        assert_eq!(method_of(&auth, &lowercase), Some(AuthMethod::Bearer));

        let named_user = headers(&[("authorization", &basic("alice", "s3cret-token"))]);
        assert_eq!(method_of(&auth, &named_user), Some(AuthMethod::Basic));
        let any_user = headers(&[("authorization", &basic("", "s3cret-token"))]);
        assert_eq!(method_of(&auth, &any_user), Some(AuthMethod::Basic));

        let cookie_header = format!("{SESSION_COOKIE_NAME}={cookie}; other=1");
        let session = headers(&[("cookie", &cookie_header)]);
        assert_eq!(method_of(&auth, &session), Some(AuthMethod::SessionCookie));
        assert_eq!(AuthMethod::SessionCookie.as_str(), "cookie");
    }

    #[test]
    fn wrong_or_malformed_credentials_are_rejected() {
        let auth = token();
        assert_eq!(auth.authorize(&HeaderMap::new()), Err(Unauthenticated));
        let denied = |pairs: &[(&'static str, &str)]| auth.authorize(&headers(pairs));

        assert_eq!(
            denied(&[("authorization", "Bearer wrong")]),
            Err(Unauthenticated)
        );
        assert_eq!(
            denied(&[("authorization", "Bearer s3cret-tokens")]),
            Err(Unauthenticated)
        );
        assert_eq!(
            denied(&[("authorization", &basic("alice", "wrong"))]),
            Err(Unauthenticated)
        );
        assert_eq!(
            denied(&[("authorization", "Basic !!!")]),
            Err(Unauthenticated)
        );
        assert_eq!(
            denied(&[("authorization", "Basic dXNlcg")]),
            Err(Unauthenticated)
        );
        assert_eq!(
            denied(&[("authorization", "Digest abc")]),
            Err(Unauthenticated)
        );
        assert_eq!(
            denied(&[("cookie", "x_disk_session=deadbeef")]),
            Err(Unauthenticated)
        );
    }

    #[test]
    fn session_cookie_derives_from_the_token_without_containing_it() {
        let first = token();
        let rotated = GatewayAuth::new(Some(SecretString::new("rotated")));
        let value = first.session_cookie_value().expect("cookie value");

        assert!(!value.contains("s3cret-token"));
        assert_eq!(value.len(), 64, "sha256 in hex");
        assert_eq!(value, first.session_cookie_value().unwrap());
        assert_ne!(value, rotated.session_cookie_value().unwrap());
        let set_cookie = first.session_cookie().expect("set-cookie");
        let header = set_cookie.to_str().expect("visible ASCII");
        assert!(header.contains("HttpOnly") && header.contains("SameSite=Lax"));
    }

    #[test]
    fn webdav_challenge_offers_basic_and_bearer() {
        let challenge = www_authenticate();
        let challenge = challenge.to_str().expect("visible ASCII");
        assert!(challenge.starts_with("Basic realm=\"x-disk\""));
        assert!(challenge.contains("Bearer realm=\"x-disk\""));
    }
}
