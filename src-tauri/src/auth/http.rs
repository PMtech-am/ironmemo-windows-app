//! Token endpoint client (authorization-code exchange and refresh) over ureq with native TLS.
//!
//! ureq is built with only the `native-tls` feature: the default Rustls provider is not compiled in and the
//! default root store would panic (docs/04 section 10.3). [`token_agent`] therefore always selects
//! `TlsProvider::NativeTls` (Windows schannel) with `RootCerts::PlatformVerifier` (the Windows trust store,
//! which also covers corporate TLS inspection).
//!
//! Redirects are never followed (S6 / D93): the token endpoint has no reason to send one, and following it would
//! repeat the request somewhere else. A 3xx answer is returned as it is and reported as an error.

use std::time::Duration;

use serde_json::Value;
use ureq::config::{ConfigBuilder, RedirectAuthHeaders};
use ureq::typestate::AgentScope;

use super::{AuthError, GrantRefusal, REDIRECT_URI};
use crate::logging::redact;

/// Largest token response the client reads.
const MAX_RESPONSE_BYTES: u64 = 64 * 1024;
/// Lifetime assumed when the server omits `expires_in`.
pub const DEFAULT_EXPIRES_IN: Duration = Duration::from_secs(300);

/// Credentials returned by the token endpoint. Deliberately not `Debug`: it must never be printed.
pub struct TokenGrant {
    /// Short-lived access credential (memory only).
    pub access_token: String,
    /// Long-lived refresh credential (Credential Manager); `None` when the server keeps the old one.
    pub refresh_token: Option<String>,
    /// Lifetime of the access credential.
    pub expires_in: Duration,
}

/// The OAuth token endpoint of the fallback sign-in (a fake in tests).
pub trait TokenEndpoint: Send + Sync {
    /// `grant_type=authorization_code` with the PKCE verifier.
    fn exchange_code(&self, code: &str, verifier: &str) -> Result<TokenGrant, AuthError>;
    /// `grant_type=refresh_token`.
    fn refresh(&self, refresh_token: &str) -> Result<TokenGrant, AuthError>;
}

/// The HTTP agent for the token endpoint.
pub fn token_agent() -> ureq::Agent {
    token_agent_config().build().into()
}

/// The configuration of [`token_agent`] (the mandatory TLS setup, kept verbatim). `max_redirects(0)` returns a 3xx
/// answer as it is instead of following it, and `redirect_auth_headers` is pinned to `Never` so that a library update
/// cannot start forwarding credentials. The tests build their loopback agent from it too.
pub(crate) fn token_agent_config() -> ConfigBuilder<AgentScope> {
    use ureq::tls::{RootCerts, TlsConfig, TlsProvider};
    ureq::Agent::config_builder()
        .tls_config(TlsConfig::builder().provider(TlsProvider::NativeTls).root_certs(RootCerts::PlatformVerifier).build())
        .http_status_as_error(false)
        .max_redirects(0)
        .redirect_auth_headers(RedirectAuthHeaders::Never)
        .timeout_global(Some(std::time::Duration::from_secs(60)))
        .user_agent(concat!("IronMemoRecorder/", env!("CARGO_PKG_VERSION")))
}

/// Token endpoint over ureq.
pub struct UreqTokenEndpoint {
    agent: ureq::Agent,
    token_url: String,
    client_id: String,
}

impl UreqTokenEndpoint {
    /// Production client with [`token_agent`].
    pub fn new(token_url: &url::Url, client_id: &str) -> Self {
        Self::with_agent(token_agent(), token_url.as_str(), client_id)
    }

    /// Client with a given agent (tests use one without proxy discovery).
    pub fn with_agent(agent: ureq::Agent, token_url: &str, client_id: &str) -> Self {
        Self { agent, token_url: token_url.to_string(), client_id: client_id.to_string() }
    }

    fn post(&self, form: &[(&str, &str)]) -> Result<TokenGrant, AuthError> {
        let mut response = self
            .agent
            .post(&self.token_url)
            .header("Accept", "application/json")
            .send_form(form.iter().copied())
            .map_err(|e| AuthError::Network(redact(&e.to_string())))?;
        let status = response.status().as_u16();
        let body: Option<Value> = response.body_mut().with_config().limit(MAX_RESPONSE_BYTES).read_json().ok();
        interpret_response(status, body)
    }
}

impl TokenEndpoint for UreqTokenEndpoint {
    fn exchange_code(&self, code: &str, verifier: &str) -> Result<TokenGrant, AuthError> {
        self.post(&[
            ("grant_type", "authorization_code"),
            ("code", code),
            ("redirect_uri", REDIRECT_URI),
            ("client_id", &self.client_id),
            ("code_verifier", verifier),
        ])
    }

    fn refresh(&self, refresh_token: &str) -> Result<TokenGrant, AuthError> {
        self.post(&[("grant_type", "refresh_token"), ("refresh_token", refresh_token), ("client_id", &self.client_id)])
    }
}

/// Map a token endpoint answer (RFC 6749 sections 5.1 and 5.2) to a grant or an error.
pub fn interpret_response(status: u16, body: Option<Value>) -> Result<TokenGrant, AuthError> {
    if (200..300).contains(&status) {
        let body = body.ok_or_else(|| AuthError::Protocol(format!("HTTP {status} without a JSON body")))?;
        return parse_grant(&body);
    }
    if (300..400).contains(&status) {
        return Err(AuthError::Protocol(format!(
            "the token endpoint answered with a redirect (HTTP {status}); redirects are not followed"
        )));
    }
    let error_code = body
        .as_ref()
        .and_then(|b| b.get("error"))
        .and_then(Value::as_str)
        .map(|c| c.chars().filter(|ch| ch.is_ascii_alphanumeric() || *ch == '_').take(64).collect::<String>())
        .unwrap_or_default();
    match (status, error_code.as_str()) {
        // OAuth does not say why a grant ended; "session expired, sign in again" is the honest reading for the person.
        (400 | 401, "invalid_grant") => Err(AuthError::InvalidGrant(GrantRefusal::Expired)),
        (408 | 429, _) | (500..=599, _) => Err(AuthError::Network(format!("token endpoint answered HTTP {status}"))),
        (_, "") => Err(AuthError::Protocol(format!("HTTP {status}"))),
        (_, code) => Err(AuthError::Protocol(format!("HTTP {status}: {code}"))),
    }
}

fn parse_grant(body: &Value) -> Result<TokenGrant, AuthError> {
    let access = body
        .get("access_token")
        .and_then(Value::as_str)
        .filter(|v| !v.is_empty())
        .ok_or_else(|| AuthError::Protocol("response without an access credential".to_string()))?;
    if let Some(kind) = body.get("token_type").and_then(Value::as_str) {
        if !kind.eq_ignore_ascii_case("bearer") {
            return Err(AuthError::Protocol(format!("unsupported credential type {kind:.32}")));
        }
    }
    let refresh = body.get("refresh_token").and_then(Value::as_str).filter(|v| !v.is_empty()).map(str::to_string);
    let expires_in = match body.get("expires_in") {
        Some(Value::Number(n)) => n.as_u64(),
        Some(Value::String(s)) => s.trim().parse::<u64>().ok(),
        _ => None,
    }
    .filter(|secs| *secs > 0)
    .map(Duration::from_secs)
    .unwrap_or(DEFAULT_EXPIRES_IN);
    Ok(TokenGrant { access_token: access.to_string(), refresh_token: refresh, expires_in })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;
    use ureq::tls::{RootCerts, TlsProvider};

    /// One-shot HTTP server on 127.0.0.1: answers `status` + `body` and returns the request it received.
    fn serve_once(status: &'static str, body: &'static str) -> (String, std::thread::JoinHandle<String>) {
        serve_once_with(status, String::new(), body)
    }

    /// [`serve_once`] with extra header lines (each ending in CRLF) in the answer.
    fn serve_once_with(status: &'static str, headers: String, body: &'static str) -> (String, std::thread::JoinHandle<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/oauth/token", listener.local_addr().unwrap());
        let handle = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut head = String::new();
            let mut content_length = 0usize;
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    content_length = v.trim().parse().unwrap();
                }
                head.push_str(&line);
                if line == "\r\n" || line.is_empty() {
                    break;
                }
            }
            let mut body_in = vec![0u8; content_length];
            reader.read_exact(&mut body_in).unwrap();
            let mut stream = stream;
            let reply = format!(
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(reply.as_bytes()).unwrap();
            head + &String::from_utf8(body_in).unwrap()
        });
        (url, handle)
    }

    /// The production configuration without proxy discovery and with a shorter time limit.
    fn loopback_agent() -> ureq::Agent {
        token_agent_config().timeout_global(Some(Duration::from_secs(10))).proxy(None).build().into()
    }

    #[test]
    fn token_agent_uses_native_tls_with_the_windows_trust_store() {
        let agent = token_agent();
        let tls = agent.config().tls_config();
        assert_eq!(tls.provider(), TlsProvider::NativeTls);
        assert!(matches!(tls.root_certs(), RootCerts::PlatformVerifier));
        assert!(!agent.config().http_status_as_error());
        assert_eq!(agent.config().max_redirects(), 0, "redirects are never followed");
        assert_eq!(agent.config().redirect_auth_headers(), RedirectAuthHeaders::Never);
    }

    #[test]
    fn a_redirect_is_an_error_and_its_target_is_never_asked() {
        // A second listener stands for wherever `Location` points: it must never see a connection.
        let target = TcpListener::bind("127.0.0.1:0").unwrap();
        target.set_nonblocking(true).unwrap();
        let location = format!("http://{}/oauth/token", target.local_addr().unwrap());
        let (url, server) = serve_once_with("302 Found", format!("Location: {location}\r\n"), "");
        let endpoint = UreqTokenEndpoint::with_agent(loopback_agent(), &url, "desktop-client");
        match endpoint.refresh("old-refresh") {
            Err(AuthError::Protocol(message)) => assert!(message.contains("redirect (HTTP 302)"), "{message}"),
            Err(other) => panic!("expected a protocol error, got {other:?}"),
            Ok(_) => panic!("a redirect must not produce a grant"),
        }
        assert!(server.join().unwrap().contains("grant_type=refresh_token"));
        match target.accept() {
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {}
            Err(err) => panic!("the redirect target could not be checked: {err}"),
            Ok(_) => panic!("the redirect target was contacted"),
        }
        for status in [301, 303, 307, 308] {
            let err = interpret_response(status, Some(serde_json::json!({"error":"invalid_grant"}))).err();
            assert!(matches!(err, Some(AuthError::Protocol(ref m)) if m.contains("redirect")), "HTTP {status}: {err:?}");
        }
    }

    #[test]
    fn code_exchange_posts_the_pkce_form_and_parses_the_grant() {
        let (url, server) =
            serve_once("200 OK", r#"{"access_token":"at-1","refresh_token":"rt-1","expires_in":"3600","token_type":"Bearer"}"#);
        let endpoint = UreqTokenEndpoint::with_agent(loopback_agent(), &url, "desktop-client");
        let grant = endpoint.exchange_code("auth-code-1", "verifier-1").unwrap();
        assert_eq!(grant.access_token, "at-1");
        assert_eq!(grant.refresh_token.as_deref(), Some("rt-1"));
        assert_eq!(grant.expires_in, Duration::from_secs(3600));

        let request = server.join().unwrap();
        assert!(request.starts_with("POST /oauth/token HTTP/1.1"));
        assert!(request.to_ascii_lowercase().contains("content-type: application/x-www-form-urlencoded"));
        for part in [
            "grant_type=authorization_code",
            "code=auth-code-1",
            "redirect_uri=ironmemo%3A%2F%2Fauth%2Fcallback",
            "client_id=desktop-client",
            "code_verifier=verifier-1",
        ] {
            assert!(request.contains(part), "form lacks {part}");
        }
    }

    #[test]
    fn refused_grants_and_server_errors_are_classified() {
        let (url, server) = serve_once("400 Bad Request", r#"{"error":"invalid_grant","error_description":"expired"}"#);
        let endpoint = UreqTokenEndpoint::with_agent(loopback_agent(), &url, "desktop-client");
        assert!(matches!(endpoint.refresh("old-refresh"), Err(AuthError::InvalidGrant(GrantRefusal::Expired))));
        assert!(server.join().unwrap().contains("grant_type=refresh_token"));

        assert!(matches!(interpret_response(503, None), Err(AuthError::Network(_))));
        assert!(
            matches!(interpret_response(400, Some(serde_json::json!({"error":"invalid_client"}))), Err(AuthError::Protocol(m)) if m.contains("invalid_client"))
        );
        assert!(matches!(interpret_response(200, Some(serde_json::json!({"token_type":"bearer"}))), Err(AuthError::Protocol(_))));
        assert!(matches!(
            interpret_response(200, Some(serde_json::json!({"access_token":"a","token_type":"mac"}))),
            Err(AuthError::Protocol(_))
        ));
        let grant = interpret_response(200, Some(serde_json::json!({"access_token":"a"}))).unwrap();
        assert_eq!(grant.expires_in, DEFAULT_EXPIRES_IN);
        assert!(grant.refresh_token.is_none());
    }
}
