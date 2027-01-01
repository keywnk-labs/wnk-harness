//! Interactive authorization for an approved HTTP endpoint. No tokens are written to disk.
use super::{Authorized, Error, client, trust::Secrets};
use crate::Cancel;
use rmcp::transport::auth::{AuthorizationManager, AuthorizationRequest, AuthorizationSession};
use std::time::Duration;
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::TcpListener,
};
use url::Url;

/// A pending PKCE authorization bound to an ephemeral IPv4 loopback port.
pub struct Login {
    listener: TcpListener,
    session: AuthorizationSession,
    endpoint: String,
    project: bool,
    secrets: Secrets,
}

/// Credentials are scoped to the configured resource and origin of the settings.
pub struct Credentials {
    manager: AuthorizationManager,
    endpoint: String,
    project: bool,
}

fn endpoint(plan: &Authorized) -> Result<&str, Error> {
    let url = plan.server.url.as_deref().ok_or(Error::Invalid("OAuth requires an HTTP server".into()))?;
    if plan.variables.keys().any(|name| name.eq_ignore_ascii_case("authorization")) {
        return Err(Error::Invalid("Remove the Authorization header before using OAuth".into()));
    }
    Ok(url)
}

/// Why a step failed, without the credentials of the settings: the address that did not answer,
/// or what the issuer said of the request.
fn failed(step: &'static str, why: impl std::fmt::Display, secrets: &Secrets) -> Error {
    Error::OAuth { step, reason: super::reason(why, secrets) }
}

/// How long the client may take to find the issuer and to register with it.
const START_SECONDS: u64 = 45;
/// How long the user has in the browser.
const SIGN_IN_SECONDS: u64 = 300;
/// How long a token may take to be renewed.
const TOKEN_SECONDS: u64 = 30;

/// Run a step on the thread of the connections until it is done, stopped or late. The caller
/// waits here, as it does for a connection: a host needs no runtime of its own.
fn wait<T>(cancel: &Cancel, seconds: u64, future: impl Future<Output = Result<T, Error>>) -> Result<T, Error> {
    client::worker()?.block_on(async {
        tokio::select! {
            biased;
            _=client::stopped(cancel)=>Err(Error::Stopped),
            result=tokio::time::timeout(Duration::from_secs(seconds),future)=>result.map_err(|_| Error::Timeout)?,
        }
    })
}

impl Login {
    /// Discover resource and issuer metadata. Use a public client ID or dynamic registration.
    pub fn start(plan: &Authorized, client_id: Option<&str>, cancel: &Cancel) -> Result<Self, Error> {
        wait(cancel, START_SECONDS, Self::prepare(plan, client_id))
    }

    async fn prepare(plan: &Authorized, client_id: Option<&str>) -> Result<Self, Error> {
        let endpoint = endpoint(plan)?.to_owned();
        super::http::install_tls();
        let secrets = plan.secrets.clone();
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.map_err(|e| failed("loopback bind", e, &secrets))?;
        let addr = listener.local_addr().map_err(|e| failed("loopback bind", e, &secrets))?;
        let mut request = AuthorizationRequest::new(format!("http://{addr}/callback"))
            .with_client_name("wnk-harness")
            .with_initial_scope_selection();
        if let Some(id) = client_id {
            request = request.with_preregistered_client(id);
        }
        let mut manager =
            AuthorizationManager::new(&endpoint).await.map_err(|e| failed("initialization", e, &secrets))?;
        let metadata =
            manager.resolve_metadata().await.map_err(|e| failed("metadata discovery", e, &secrets))?.metadata;
        manager.set_metadata(metadata);
        let session = AuthorizationSession::new(manager, request)
            .await
            .map_err(|(_, e)| failed("client registration or PKCE setup", e, &secrets))?;
        Ok(Self { listener, session, endpoint, project: plan.server.from_project(), secrets })
    }

    /// Show this link only to the user who initiated the login.
    pub fn url(&self) -> &str {
        self.session.get_authorization_url()
    }

    /// Wait for the user to sign in at [Self::url]. Check the callback, state and issuer before
    /// exchanging the code once.
    pub fn finish(self, cancel: &Cancel) -> Result<Credentials, Error> {
        wait(cancel, SIGN_IN_SECONDS, self.receive())
    }

    async fn receive(mut self) -> Result<Credentials, Error> {
        let state = Url::parse(self.url()).ok().and_then(|u| param(&u, "state"));
        let state = state.ok_or_else(|| failed("state setup", "the link holds no state", &self.secrets))?;
        loop {
            let accepted = self.listener.accept().await;
            let (mut stream, _) = accepted.map_err(|e| failed("loopback callback", e, &self.secrets))?;
            let mut line = String::new();
            let mut reader = BufReader::new((&mut stream).take(8192));
            let read = tokio::time::timeout(Duration::from_secs(3), reader.read_line(&mut line)).await;
            let response =
                if matches!(read, Ok(Ok(_))) { callback(&line, &self.session.redirect_uri, &state) } else { None };
            let Some(url) = response else {
                let _ =
                    stream.write_all(b"HTTP/1.1 400 Bad Request\r\nConnection: close\r\n\r\nInvalid callback").await;
                continue;
            };
            // The code is spent by now, but it is still no text to show.
            if let Some(code) = param(&url, "code") {
                self.secrets.credential(code);
            }
            let result = self.session.handle_callback_url(url.as_str()).await;
            let message = if result.is_ok() {
                "200 OK\r\nConnection: close\r\n\r\nSigned in. You may close this tab."
            } else {
                "400 Bad Request\r\nConnection: close\r\n\r\nSign-in failed. Return to the terminal."
            };
            let _ = stream.write_all(format!("HTTP/1.1 {message}").as_bytes()).await;
            result.map_err(|e| failed("authorization response or token exchange", e, &self.secrets))?;
            return Ok(Credentials {
                manager: self.session.auth_manager,
                endpoint: self.endpoint,
                project: self.project,
            });
        }
    }
}

fn param(url: &Url, key: &str) -> Option<String> {
    let mut values = url.query_pairs().filter(|(name, _)| name == key);
    let value = values.next()?.1.into_owned();
    (values.next().is_none() && !value.is_empty()).then_some(value)
}

fn callback(line: &str, redirect: &str, state: &str) -> Option<Url> {
    let target = line.strip_suffix("\r\n")?.strip_prefix("GET ")?.split_once(" HTTP/")?.0;
    let query = target.strip_prefix("/callback?")?;
    let mut url = Url::parse(redirect).ok()?;
    url.set_query(Some(query));
    (param(&url, "state")? == state).then_some(url)
}

impl Credentials {
    /// Recheck the endpoint before adding a bearer token. Refresh expired tokens through the SDK.
    pub fn authorize(&self, plan: &mut Authorized, cancel: &Cancel) -> Result<(), Error> {
        if endpoint(plan)? != self.endpoint || plan.server.from_project() != self.project {
            return Err(Error::Auth);
        }
        let renewed = async { self.manager.get_access_token().await.map_err(|_| Error::Auth) };
        let token = wait(cancel, TOKEN_SECONDS, renewed)?;
        plan.variables.insert("Authorization".into(), format!("Bearer {token}"));
        plan.secrets.credential(token);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn callback_is_bound_to_path_and_unique_state() {
        let redirect = "http://127.0.0.1:4221/callback";
        let parse = |target: &str| callback(&format!("GET {target} HTTP/1.1\r\n"), redirect, "ok");
        for invalid in [
            "/callback?state=no",
            "/callback?state=ok&state=bad",
            "//other/callback?state=ok",
            "/callback/other?state=ok",
        ] {
            assert!(parse(invalid).is_none());
        }
        let url = parse("/callback?code=token&state=ok").unwrap();
        assert_eq!(url.host_str(), Some("127.0.0.1"));
        assert_eq!(param(&url, "code").as_deref(), Some("token"));
    }

    #[test]
    fn loopback_flow_uses_pkce_and_binds_credentials_to_one_resource() {
        use crate::mcp::Config;
        use std::io::{BufRead, BufReader, Read, Write};
        let issuer = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let origin = format!("http://{}", issuer.local_addr().unwrap());
        let base = origin.clone();
        let mock = std::thread::spawn(move || {
            loop {
                let (mut socket, _) = issuer.accept().unwrap();
                let mut input = BufReader::new(&mut socket);
                let mut request = String::new();
                input.read_line(&mut request).unwrap();
                let mut size = 0;
                loop {
                    let mut line = String::new();
                    input.read_line(&mut line).unwrap();
                    if line.trim().is_empty() {
                        break;
                    }
                    if let Some(len) = line.to_lowercase().strip_prefix("content-length:") {
                        size = len.trim().parse().unwrap();
                    }
                }
                let mut body = vec![0; size];
                input.read_exact(&mut body).unwrap();
                let token = request.starts_with("POST /token ");
                let (code, data) = if token {
                    assert!(String::from_utf8(body).unwrap().contains("code_verifier="));
                    (200, serde_json::json!({"access_token":"opaque-example","token_type":"Bearer","expires_in":600}))
                } else if request.contains("oauth-protected-resource") {
                    (200, serde_json::json!({"resource":format!("{base}/mcp"),"authorization_servers":[base]}))
                } else if request.contains(".well-known") {
                    (
                        200,
                        serde_json::json!({"issuer":base,"authorization_endpoint":format!("{base}/authorize"),"token_endpoint":format!("{base}/token"),"code_challenge_methods_supported":["S256"],"response_types_supported":["code"],"grant_types_supported":["authorization_code"]}),
                    )
                } else {
                    (401, serde_json::json!({}))
                };
                let reply = format!(
                    "HTTP/1.1 {code} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{data}",
                    data.to_string().len()
                );
                socket.write_all(reply.as_bytes()).unwrap();
                if token {
                    break;
                }
            }
        });
        let dir = crate::test_temp::case();
        let plan = |path: &str| {
            Config::parse(&format!("[servers.demo]\nurl='{origin}/{path}'\n"))
                .unwrap()
                .resolve("demo", dir.path(), &|_| None)
                .unwrap()
                .allow()
        };
        // A host has no runtime of its own: each step is an ordinary call that can be stopped.
        let cancel = Cancel::new();
        let mut server = plan("mcp");
        let login = Login::start(&server, Some("test-client"), &cancel).unwrap();
        let auth = Url::parse(login.url()).unwrap();
        assert_eq!(param(&auth, "code_challenge_method").as_deref(), Some("S256"));
        let mut redirect = Url::parse(&param(&auth, "redirect_uri").unwrap()).unwrap();
        redirect
            .query_pairs_mut()
            .append_pair("code", "test")
            .append_pair("state", &param(&auth, "state").unwrap())
            .append_pair("iss", &origin);
        let browser = std::thread::spawn(move || {
            let mut socket = std::net::TcpStream::connect(redirect.socket_addrs(|| None).unwrap()[0]).unwrap();
            let target = format!("{}?{}", redirect.path(), redirect.query().unwrap());
            write!(socket, "GET {target} HTTP/1.1\r\nHost: localhost\r\n\r\n").unwrap();
            let mut answer = String::new();
            socket.read_to_string(&mut answer).unwrap();
            answer
        });
        let session = login.finish(&cancel).unwrap();
        assert!(browser.join().unwrap().starts_with("HTTP/1.1 200 OK"));
        session.authorize(&mut server, &cancel).unwrap();
        assert_eq!(server.variables["Authorization"], "Bearer opaque-example");
        assert!(!server.secrets.clean("opaque-example").contains("opaque-example"));
        assert!(session.authorize(&mut plan("other"), &cancel).is_err());
        mock.join().unwrap();
    }
}
