//! The sign-in of the user to a server elsewhere, in the browser (OAuth 2.1, as MCP describes it).
//! `rmcp` does the talking. Here is what it leaves to the program: the address that the browser comes
//! back to, and where the tokens are kept.
//!
//! No address, answer or token is ever written to the log. The errors of `rmcp` can quote them.

use crate::{lock, problem::Problem};
use async_trait::async_trait;
use nexus_core::Error;
use nexus_language::tr;
use nexus_settings::{SignIns, ToolServer};
use reqwest::{StatusCode, Url, redirect::Policy};
use rmcp::transport::auth::{
    AuthClient, AuthError, AuthorizationManager, AuthorizationMetadata, CredentialRefreshGuard,
    CredentialStore, OAuthClientConfig, StoredCredentials, default_oauth_http_client,
};
use serde::{Deserialize, Serialize};
use std::{
    fmt,
    net::Ipv4Addr,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    task::block_in_place,
    time::{sleep, timeout},
};

/// How long the user may take in the browser.
const PATIENCE: Duration = Duration::from_secs(10 * 60);
/// How long the browser may take to send its request. It also opens connections that it does not use.
const REQUEST: Duration = Duration::from_secs(1);
const LONGEST_REQUEST: usize = 32 * 1024;
const CALLBACK: &str = "/callback";

/// Shows an address in the browser.
pub type Browser = Box<dyn FnOnce(&str) -> Result<(), Error> + Send>;

/// Why there is no sign-in.
#[derive(Debug)]
pub enum Trouble {
    /// The user said no in the browser.
    Denied,
    TimedOut,
    Cancelled,
    /// It can work later.
    Unreachable,
    /// The server does not take programs that it does not know.
    NotRegistered,
    /// The server wants it in a way that this program does not take, for this reason.
    Unsupported(&'static str),
    /// Something is wrong here or there: this step. Only the log names it.
    Broken(&'static str),
    /// The system does not keep the tokens.
    NotKept(String),
}

impl Trouble {
    /// For the user.
    pub fn text(&self) -> String {
        match self {
            Self::Denied => tr!(
                "你在网页上拒绝了授权，没有登录。",
                "You declined the request in the browser, so you’re not signed in."
            ),
            Self::TimedOut => tr!(
                "等了 10 分钟，浏览器里还没有完成登录，请重试。",
                "The sign-in wasn’t finished in the browser within 10 minutes. Try again."
            ),
            Self::Cancelled => String::new(),
            Self::Unreachable => tr!(
                "暂时连不上登录服务，请检查网络，或者稍后再试。",
                "Couldn’t reach the sign-in service. Check the network, or try again later."
            ),
            Self::NotRegistered => tr!(
                "对方没有接受 Mr Six 的登记，可能不支持这种登录。可以点“修改”，在请求头里填密钥。",
                "The server didn’t register Mr Six, so it may not support this kind of sign-in. You can choose “Edit” and enter a key as a header."
            ),
            Self::Unsupported(_) => tr!(
                "Mr Six 不支持这个服务的登录方式。可以点“修改”，在请求头里填密钥。",
                "Mr Six doesn’t support the way this server signs you in. You can choose “Edit” and enter a key as a header."
            ),
            Self::Broken(_) => tr!(
                "登录没有完成，请重试。",
                "The sign-in didn’t finish. Try again."
            ),
            Self::NotKept(error) => tr!(
                "系统没能保存登录信息：{error}",
                "The system couldn’t save the sign-in: {error}"
            ),
        }
    }
}

/// For the log.
impl fmt::Display for Trouble {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            Self::Denied => write!(f, "the user has declined"),
            Self::TimedOut => write!(f, "the browser did not come back in time"),
            Self::Cancelled => write!(f, "cancelled"),
            Self::Unreachable => write!(f, "the sign-in service cannot be reached"),
            Self::NotRegistered => write!(f, "this program is not registered"),
            Self::Unsupported(why) => write!(f, "the server wants something else: {why}"),
            Self::Broken(step) => write!(f, "something is wrong with this step: {step}"),
            Self::NotKept(_) => write!(f, "the system does not keep it"),
        }
    }
}

/// What the system keeps of a sign-in.
#[derive(Deserialize, Serialize)]
struct Kept {
    #[serde(flatten)]
    more: More,
    credentials: StoredCredentials,
}

/// What `credentials` has no place for.
#[derive(Clone, Default, Deserialize, Serialize)]
struct More {
    /// Some servers give one to a program that registers.
    client_secret: Option<String>,
    /// How the server has asked for the sign-in. Some say only there where to read about it.
    challenge: Option<String>,
}

/// The account of the user at one server.
#[derive(Clone)]
pub struct Account {
    place: SignIns,
    name: String,
    url: String,
    more: Arc<Mutex<More>>,
    /// A token for the renewal works only once.
    renewal: Arc<tokio::sync::Mutex<()>>,
}

impl Account {
    pub fn new(place: SignIns, name: &str, server: &ToolServer) -> Self {
        Self {
            place,
            name: name.into(),
            url: server.url.trim().into(),
            more: Arc::default(),
            renewal: Arc::default(),
        }
    }

    /// Without what follows the `?`, which can be a key and does not say which server it is.
    fn address(&self) -> Result<Url, AuthError> {
        let mut url = Url::parse(&self.url)?;
        url.set_query(None);
        url.set_fragment(None);
        Ok(url)
    }

    async fn manager(&self) -> Result<AuthorizationManager, AuthError> {
        // The usual one refuses 198.18.0.0/15, but some proxies give every name an address of these.
        let client = Arc::new(default_oauth_http_client()?);
        let mut manager =
            AuthorizationManager::new_with_oauth_http_client(self.address()?, client).await?;
        manager.set_credential_store(self.clone());
        Ok(manager)
    }

    fn kept(&self) -> Option<Kept> {
        let text = block_in_place(|| self.place.load(&self.name, &self.url));
        let text = text.unwrap_or_else(|error| {
            log::warn!("{}: cannot read the sign-in: {error}", self.name);
            None
        });
        let kept = serde_json::from_str(&text?);
        // The error could quote a token.
        kept.inspect_err(|_| log::warn!("{}: the kept sign-in is damaged", self.name))
            .ok()
    }

    /// Something that sends the token of the user with each request and renews it. None if the user is
    /// not signed in. This never opens the browser.
    pub async fn client(&self) -> Result<Option<AuthClient<reqwest::Client>>, Problem> {
        let Some(kept) = self.kept() else {
            return Ok(None);
        };
        let ready = async {
            let mut manager = self.manager().await?;
            let challenge = kept.more.challenge.as_deref();
            let found = manager.resolve_metadata_from_challenge(challenge).await?;
            let metadata = found.metadata;
            // A site that is down can lead to other addresses, and none of them may get the tokens.
            let issuer = metadata.issuer.as_ref().unwrap_or(&metadata.token_endpoint);
            if kept.credentials.issuer.as_ref() != Some(issuer) || !self.is_safe(&metadata) {
                log::warn!("{}: the sign-in service is not the same now", self.name);
                return Err(AuthError::NoAuthorizationSupport);
            }
            manager.set_metadata(metadata);
            if !manager.initialize_from_store().await? {
                return Ok(None);
            }
            if let Some(secret) = kept.more.client_secret {
                let id = kept.credentials.client_id;
                let client = OAuthClientConfig::new(id, self.address()?);
                manager.configure_client(client.with_client_secret(secret))?;
            }
            Ok(Some(manager))
        };
        let manager = ready.await.map_err(|error| match error {
            AuthError::DiscoveryRequestFailed { .. } => {
                Problem::Unreachable("no answer about the sign-in".into())
            }
            _ => Problem::NotRenewed,
        })?;
        let http = reqwest::Client::builder()
            .pool_max_idle_per_host(0)
            .redirect(near())
            .build()
            .map_err(|_| Problem::Strange("the client for HTTP"))?;
        Ok(manager.map(|manager| AuthClient::new(http, manager)))
    }

    /// Let the user sign in with the browser, and wait for that. `challenge` is how the server has asked
    /// for it. Without that, it is as the last time.
    pub async fn sign_in(&self, challenge: Option<&str>, browser: Browser) -> Result<(), Trouble> {
        let broken = |step| move |_| Trouble::Broken(step);
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await;
        let listener = listener.map_err(|_| Trouble::Broken("local address"))?;
        let port = listener.local_addr();
        let port = port.map_err(|_| Trouble::Broken("local address"))?.port();
        let back = format!("http://127.0.0.1:{port}{CALLBACK}");

        let mut manager = self.manager().await.map_err(broken("address"))?;
        let challenge = challenge.map(String::from);
        let challenge = challenge.or_else(|| self.kept()?.more.challenge);
        let found = manager.resolve_metadata_from_challenge(challenge.as_deref());
        let found = found.await;
        let found = found.map_err(|error| match error {
            AuthError::DiscoveryRequestFailed { .. } => Trouble::Unreachable,
            AuthError::AuthorizationServerMissingIssuer { .. } => {
                Trouble::Unsupported("the service does not name itself")
            }
            _ => Trouble::Broken("discovery"),
        })?;
        if !self.is_safe(&found.metadata) {
            return Err(Trouble::Unsupported("no HTTPS"));
        }
        manager.set_metadata(found.metadata);
        let scopes = manager.select_initial_scopes(&[]).await;
        let scopes: Vec<_> = scopes.iter().map(String::as_str).collect();
        let client = manager.register_client("Mr Six", &back, &scopes).await;
        let client = client.map_err(|error| match error {
            AuthError::RegistrationFailed(why) if is_for_now(&why) => Trouble::Unreachable,
            AuthError::RegistrationFailed(_) => Trouble::NotRegistered,
            AuthError::PkceUnsupported => Trouble::Unsupported("no S256"),
            _ => Trouble::Broken("registration"),
        })?;
        *lock(&self.more) = More {
            client_secret: client.client_secret,
            challenge,
        };
        let page = manager.get_authorization_url(&scopes).await;
        let page = page.map_err(broken("address of the page"))?;
        let state = field(&page, "state").ok_or(Trouble::Broken("state"))?;
        block_in_place(|| browser(&page)).map_err(|_| Trouble::Broken("browser"))?;

        let visit = timeout(PATIENCE, wait(&listener, &state)).await;
        let visit = visit.map_err(|_| Trouble::TimedOut)?;
        let result = match visit.code {
            Ok(code) => {
                let issuer = visit.issuer.as_deref();
                let tokens = manager.exchange_code_for_token_with_issuer(&code, &state, issuer);
                tokens.await.map(drop).map_err(|error| match error {
                    AuthError::CredentialStoreError(error) => Trouble::NotKept(error),
                    // `rmcp` cannot rule out then that another service has sent the browser back.
                    AuthError::AuthorizationServerMissingIssuer { .. } => Trouble::Unsupported(
                        "the browser came back without the name of the service",
                    ),
                    _ => Trouble::Broken("tokens"),
                })
            }
            Err(trouble) => Err(trouble),
        };
        let text = match &result {
            Ok(()) => tr!(
                "登录完成，可以关掉这个页面，回到 Mr Six。",
                "You’re signed in. Close this page and go back to Mr Six."
            ),
            Err(trouble) => trouble.text(),
        };
        // The sign-in does not depend on it.
        tokio::spawn(answer(visit.stream, "200 OK", text));
        result
    }

    /// Whether the code and the tokens only travel encrypted. If the user has given an address without
    /// it, for example on this computer, that also holds for the rest.
    fn is_safe(&self, metadata: &AuthorizationMetadata) -> bool {
        let plain = self.url.starts_with("http://");
        let safe = |url: &str| {
            Url::parse(url)
                .is_ok_and(|url| url.scheme() == "https" || plain && url.scheme() == "http")
        };
        safe(&metadata.authorization_endpoint)
            && safe(&metadata.token_endpoint)
            && metadata.registration_endpoint.as_deref().is_none_or(safe)
    }

    /// Delete the tokens.
    pub fn forget(&self) -> Result<(), Error> {
        block_in_place(|| self.place.remove(&self.name, &self.url))
    }
}

#[async_trait]
impl CredentialStore for Account {
    async fn load(&self) -> Result<Option<StoredCredentials>, AuthError> {
        let kept = self.kept();
        Ok(kept.map(|kept| {
            *lock(&self.more) = kept.more;
            kept.credentials
        }))
    }

    async fn save(&self, credentials: StoredCredentials) -> Result<(), AuthError> {
        let kept = Kept {
            more: lock(&self.more).clone(),
            credentials,
        };
        let text = serde_json::to_string(&kept);
        let text = text.map_err(|_| AuthError::InternalError("JSON".into()))?;
        block_in_place(|| {
            let save = || self.place.save(&self.name, &self.url, &text);
            // The old token for the renewal may already be worthless, so try once more.
            save().or_else(|_| {
                std::thread::sleep(Duration::from_millis(200));
                save()
            })
        })
        .map_err(|error| AuthError::CredentialStoreError(error.to_string()))
    }

    /// `rmcp` wants this when it finds another service than before, which can pass. Only the user or a
    /// clear refusal ends a sign-in.
    async fn clear(&self) -> Result<(), AuthError> {
        Ok(())
    }

    /// The session is over for good.
    async fn on_refresh_token_rejected(&self, _: &StoredCredentials) -> Result<(), AuthError> {
        log::warn!("{}: the sign-in is over", self.name);
        let gone = self.forget();
        gone.map_err(|error| AuthError::CredentialStoreError(error.to_string()))
    }

    async fn acquire_refresh_guard(&self) -> Result<Option<CredentialRefreshGuard>, AuthError> {
        let guard = self.renewal.clone().lock_owned().await;
        Ok(Some(CredentialRefreshGuard::new(guard)))
    }
}

/// Whether a registration can work later. `rmcp` only tells it in this text, where what the server has
/// written comes last.
fn is_for_now(why: &str) -> bool {
    let code = why.strip_prefix("HTTP ").and_then(|why| why.get(..3));
    let code = code.and_then(|code| code.parse().ok());
    why.starts_with("HTTP request error") || matches!(code, Some(408 | 425 | 429 | 500..=599))
}

/// Follow only to the same server and only where the request stays as it is, like the client that
/// `rmcp` makes for servers without a sign-in.
fn near() -> Policy {
    Policy::custom(|attempt| {
        let same = [
            StatusCode::TEMPORARY_REDIRECT,
            StatusCode::PERMANENT_REDIRECT,
        ];
        let from = attempt.previous().last().map(Url::origin);
        if from == Some(attempt.url().origin())
            && same.contains(&attempt.status())
            && attempt.previous().len() <= 10
        {
            attempt.follow()
        } else {
            attempt.stop()
        }
    })
}

fn field(url: &str, name: &str) -> Option<String> {
    let url = Url::parse(url).ok()?;
    let mut fields = url.query_pairs();
    let found = fields.find(|(key, _)| key == name);
    found.map(|(_, value)| value.into_owned())
}

/// The browser has come back, and waits for a page.
struct Visit {
    stream: TcpStream,
    code: Result<String, Trouble>,
    issuer: Option<String>,
}

/// Wait for the browser. Everything that does not know the state is turned away and changes nothing.
async fn wait(listener: &TcpListener, state: &str) -> Visit {
    loop {
        let Ok((mut stream, _)) = listener.accept().await else {
            sleep(Duration::from_millis(100)).await;
            continue;
        };
        let Ok(Some(target)) = timeout(REQUEST, target(&mut stream)).await else {
            continue;
        };
        let url = format!("http://127.0.0.1{target}");
        let path = target.split('?').next();
        if path != Some(CALLBACK) {
            tokio::spawn(answer(stream, "404 Not Found", String::new()));
            continue;
        }
        if field(&url, "state").as_deref() != Some(state) {
            log::warn!("something else than the sign-in called the local address");
            tokio::spawn(answer(stream, "400 Bad Request", String::new()));
            continue;
        }
        let code = match (field(&url, "error").as_deref(), field(&url, "code")) {
            (Some("access_denied"), _) => Err(Trouble::Denied),
            (None, Some(code)) if !code.is_empty() => Ok(code),
            _ => Err(Trouble::Broken("authorization")),
        };
        return Visit {
            stream,
            code,
            issuer: field(&url, "iss"),
        };
    }
}

/// What the request asks for, if it is one of a browser that comes back.
async fn target(stream: &mut TcpStream) -> Option<String> {
    let (mut request, mut buffer) = (Vec::new(), [0; 4096]);
    while !request.windows(4).any(|end| end == b"\r\n\r\n") {
        let count = stream.read(&mut buffer).await.ok()?;
        if count == 0 || request.len() > LONGEST_REQUEST {
            return None;
        }
        request.extend(&buffer[..count]);
    }
    let line = request.split(|byte| *byte == b'\r').next()?;
    let mut words = std::str::from_utf8(line).ok()?.split(' ');
    let get = words.next()? == "GET";
    words.next().filter(|_| get).map(String::from)
}

async fn answer(mut stream: TcpStream, status: &'static str, text: String) {
    let text = text.replace('&', "&amp;").replace('<', "&lt;");
    let body = format!(
        "<!doctype html><meta charset=utf-8><title>Mr Six</title>\
         <body style=\"font:18px system-ui;margin:20vh auto;max-width:32em;padding:0 1em\">{text}"
    );
    let all = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\n\
         Cache-Control: no-store\r\nReferrer-Policy: no-referrer\r\n\
         Content-Security-Policy: default-src 'none'; style-src 'unsafe-inline'\r\n\
         Connection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = timeout(Duration::from_secs(2), stream.write_all(all.as_bytes())).await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nothing_leaves_https() {
        let safe = |url: &str, token: &str| {
            let server = ToolServer {
                url: url.into(),
                ..ToolServer::default()
            };
            let place = SignIns::in_file("nowhere/config.json".as_ref());
            let metadata = serde_json::from_value(serde_json::json!({
                "authorization_endpoint": "https://a.example/authorize", "token_endpoint": token
            }));
            Account::new(place, "test", &server).is_safe(&metadata.unwrap())
        };
        assert!(safe("https://a.example/mcp", "https://a.example/token"));
        assert!(!safe("https://a.example/mcp", "http://a.example/token"));
        assert!(safe("http://127.0.0.1/mcp", "http://127.0.0.1/token"));
    }

    #[test]
    fn the_user_reads_no_names_of_steps() {
        for trouble in [
            Trouble::Denied,
            Trouble::TimedOut,
            Trouble::Unreachable,
            Trouble::NotRegistered,
            Trouble::Unsupported("no HTTPS"),
            Trouble::Broken("discovery"),
        ] {
            let text = trouble.text().replace("Mr Six", "");
            assert!(
                !text.contains(|it: char| it.is_ascii_alphabetic()),
                "{text}"
            );
        }
    }
}
