//! Signs the user in with a ChatGPT account, so that its plan pays for the answers, and keeps that
//! alive. What the service wants is in [`chatgpt`], and the settings keep the tokens.
//!
//! These requests go to the sign-in service and not to a model, so they do not pass the gate. No URL,
//! answer or token is ever written to the log.

use aws_lc_rs::{digest, rand, signature};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD as BASE64};
use nexus_core::{Cancel, Error};
use nexus_language::tr;
use nexus_services::chatgpt;
use nexus_settings::{Login, Logins};
use reqwest::{Url, header::CONTENT_TYPE, redirect::Policy};
use serde_json::Value;
use std::{
    fmt,
    io::{Read, Write},
    net::{Ipv4Addr, TcpListener, TcpStream},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

/// OpenAI recommends at least this, because some users need as long.
const PATIENCE: Duration = Duration::from_secs(10 * 60);
/// Renew the access token when it has fewer seconds left. The old one still works meanwhile.
const EARLY: u64 = 5 * 60;
/// With fewer, a request could arrive too late.
const LAST: u64 = 30;
/// How far the clock of this computer may be behind, in seconds.
const SKEW: u64 = 60;
/// Windows does not open longer addresses.
const LONGEST_URL: usize = 2000;
const LOOK: Duration = Duration::from_millis(20);

/// Why the account cannot be used. The text is for the user and never has a token.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LoginError {
    /// Nobody is signed in, or not any more.
    SignedOut,
    /// Signed in, but without the plan.
    NotAllowed,
    /// The user said no in the browser.
    Denied,
    TimedOut,
    Cancelled,
    /// It can work later.
    Unreachable,
    /// The browser came back with another account than the one that was asked for.
    OtherAccount,
    /// Something is wrong here or there: this step.
    Broken(&'static str),
    /// The system does not keep or hand out the tokens.
    NotKept(String),
}

impl fmt::Display for LoginError {
    fn fmt(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
        let text = match self {
            Self::SignedOut => tr!(
                "ChatGPT 的登录已失效，请到“设置 → 模型 → 当前对话”里重新登录。",
                "The ChatGPT sign-in has ended. Sign in again under Settings → Models → Current chat."
            ),
            Self::NotAllowed => tr!(
                "已登录 ChatGPT，但还没有允许 Mr Six 使用订阅，请到“设置 → 模型 → 当前对话”里允许。",
                "You’re signed in to ChatGPT, but Mr Six may not use your plan yet. Allow it under Settings → Models → Current chat."
            ),
            Self::Denied => tr!(
                "你在网页上拒绝了授权，没有登录。",
                "You declined the request in the browser, so you’re not signed in."
            ),
            Self::TimedOut => tr!(
                "等了 10 分钟，浏览器里还没有完成登录，请重试。",
                "The sign-in wasn’t finished in the browser within 10 minutes. Try again."
            ),
            Self::Cancelled => tr!("已取消登录。", "Sign-in canceled."),
            Self::Unreachable => tr!(
                "暂时连不上 ChatGPT 的登录服务，请检查网络后重试。",
                "Couldn’t reach the ChatGPT sign-in service. Check the network and try again."
            ),
            Self::OtherAccount => tr!(
                "登录的不是原来的 ChatGPT 账号。要换账号，请点“使用其他账号”。",
                "That’s a different ChatGPT account. To switch, choose “Use another account”."
            ),
            Self::Broken(step) => tr!(
                "ChatGPT 登录没有完成（{step}），请重试。",
                "The ChatGPT sign-in didn’t finish ({step}). Try again."
            ),
            Self::NotKept(error) => tr!(
                "系统没能保存或读出 ChatGPT 的登录信息：{error}",
                "The system couldn’t save or read the ChatGPT sign-in: {error}"
            ),
        };
        formatter.write_str(&text)
    }
}

impl std::error::Error for LoginError {}

impl LoginError {
    fn not_kept(error: Error) -> Self {
        Self::NotKept(error.to_string())
    }
}

#[derive(Clone)]
pub struct Account {
    logins: Logins,
    /// Only tests have another one than OpenAI.
    issuer: String,
}

impl Account {
    /// The one that belongs to the settings in use.
    pub fn usual() -> Result<Self, Error> {
        Ok(Self {
            logins: Logins::usual()?,
            issuer: chatgpt::ISSUER.into(),
        })
    }

    #[cfg(test)]
    pub fn for_test(logins: Logins, issuer: String) -> Self {
        Self { logins, issuer }
    }

    /// What is known of the account now.
    pub fn login(&self) -> Result<Login, LoginError> {
        self.logins.load().map_err(LoginError::not_kept)
    }

    fn change<T>(
        &self,
        change: impl FnOnce(&mut Login) -> Result<T, LoginError>,
    ) -> Result<T, LoginError> {
        let _lock = self.logins.lock().map_err(LoginError::not_kept)?;
        let old = self.login()?;
        let mut login = old.clone();
        let result = change(&mut login);
        if login != old && self.logins.save(&login).is_err() {
            // The old token for the renewal may already be worthless, so try once more.
            thread::sleep(Duration::from_millis(200));
            self.logins.save(&login).map_err(LoginError::not_kept)?;
        }
        result
    }

    /// Let the user sign in with the browser, which `open` shows. This waits for the user, and saves
    /// the account when everything about it is verified. The account may still lack the plan, see
    /// [`Login::pays`]. `other` is for another account than the last time.
    pub fn sign_in(
        &self,
        other: bool,
        open: impl FnOnce(&str) -> Result<(), Error>,
        cancel: &Cancel,
    ) -> Result<Login, LoginError> {
        let broken = |step| move |_| LoginError::Broken(step);
        let listener =
            TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).map_err(broken("local address"))?;
        let port = listener.local_addr().map_err(broken("local address"))?;
        let before = self.prepare()?;
        let known = !other && !before.client_id.is_empty();
        let attempt = Attempt {
            state: random()?,
            nonce: random()?,
            verifier: random()?,
            redirect: format!("http://{port}{}", chatgpt::CALLBACK),
        };
        let url = self.page(&attempt, known.then_some(&before), &before.host)?;
        open(&url).map_err(|_| LoginError::Broken("browser"))?;
        let mut back = wait(&listener, &attempt.state, cancel)?;
        let result = self.finish(&attempt, known.then_some(&before), &back, cancel);
        back.reply(result.as_ref().map(|_| ()));
        result
    }

    /// The host has to have its name before the first sign-in.
    fn prepare(&self) -> Result<Login, LoginError> {
        let _lock = self.logins.lock().map_err(LoginError::not_kept)?;
        let mut login = self.login().unwrap_or_else(|error| {
            // Otherwise nobody could ever sign in again.
            log::warn!("begin with a new ChatGPT account: {error}");
            Login::default()
        });
        if login.host.is_empty() {
            login.host = host()?;
            self.logins.save(&login).map_err(LoginError::not_kept)?;
        }
        Ok(login)
    }

    /// The address for the browser.
    fn page(
        &self,
        attempt: &Attempt,
        known: Option<&Login>,
        host: &str,
    ) -> Result<String, LoginError> {
        let challenge = digest::digest(&digest::SHA256, attempt.verifier.as_bytes());
        let challenge = BASE64.encode(challenge);
        let mut fields = vec![
            ("response_type", "code"),
            ("redirect_uri", &attempt.redirect),
            ("scope", chatgpt::SCOPES),
            ("resource", chatgpt::RESOURCE),
            ("ext_agent_host_id", host),
            ("state", &attempt.state),
            ("nonce", &attempt.nonce),
            ("code_challenge_method", "S256"),
            ("code_challenge", &challenge),
        ];
        let mut hint = None;
        if let Some(login) = known {
            fields.push(("client_id", &login.client_id));
            if !login.email.is_empty() {
                fields.push(("login_hint", &login.email));
            }
            if login.signed_in() && !login.plan_allowed {
                // Otherwise the page would not ask again whether the plan may be used.
                fields.push(("prompt", "consent"));
            }
            hint = Some(("id_token_hint", login.id_token.as_str())).filter(|it| !it.1.is_empty());
        } else {
            fields.push(("client_id", chatgpt::NEW_CLIENT));
            fields.push(("agent_name_hint", chatgpt::AGENT));
        }
        let page = format!("{}{}", self.issuer, chatgpt::AUTHORIZE);
        let url = format!("{page}?{}", encode(&fields)?);
        if let Some(hint) = hint {
            fields.push(hint);
            let longer = format!("{page}?{}", encode(&fields)?);
            if longer.len() <= LONGEST_URL {
                return Ok(longer);
            }
        }
        Ok(url)
    }

    /// Turn what the browser brought back into an account.
    fn finish(
        &self,
        attempt: &Attempt,
        known: Option<&Login>,
        back: &Back,
        cancel: &Cancel,
    ) -> Result<Login, LoginError> {
        let code = back.code.clone()?;
        let client_id = match (known, back.client_id.clone()) {
            (Some(login), Some(id)) if id != login.client_id => {
                return Err(LoginError::OtherAccount);
            }
            (Some(login), _) => login.client_id.clone(),
            (None, Some(id)) if id != chatgpt::NEW_CLIENT => id,
            (None, _) => return Err(LoginError::Broken("client id")),
        };
        if known.is_none() {
            // The registration is valid from now on, also if the rest fails.
            self.change(|login| {
                if !login.signed_in() {
                    login.client_id.clone_from(&client_id);
                    login.subject.clear();
                    login.email.clear();
                }
                Ok(())
            })?;
        }
        let net = Net::new()?;
        let (status, body) = net.post(
            &format!("{}{}", self.issuer, chatgpt::TOKEN),
            &[
                ("grant_type", "authorization_code"),
                ("client_id", &client_id),
                ("code", &code),
                ("code_verifier", &attempt.verifier),
                ("redirect_uri", &attempt.redirect),
                ("resource", chatgpt::RESOURCE),
            ],
        )?;
        if status != 200 {
            log::warn!("the sign-in service gives no tokens: {status}");
            return Err(LoginError::Broken("tokens"));
        }
        let answer: Value =
            serde_json::from_str(&body).map_err(|_| LoginError::Broken("tokens"))?;
        let id_token = answer["id_token"].as_str().unwrap_or_default();
        let keys = net.get(&format!("{}{}", self.issuer, chatgpt::SIGNING_KEYS))?;
        let who = verify(id_token, &keys, &self.issuer, &client_id, &attempt.nonce)
            .ok_or(LoginError::Broken("ID token"))?;
        if known.is_some_and(|login| !login.subject.is_empty() && login.subject != who.subject) {
            return Err(LoginError::OtherAccount);
        }
        let mut new = Login {
            client_id,
            subject: who.subject,
            email: who.email,
            id_token: id_token.into(),
            since: now(),
            ..Login::default()
        };
        take_over(&mut new, &answer).ok_or(LoginError::Broken("tokens"))?;
        if cancel.cancelled() {
            return Err(LoginError::Cancelled);
        }
        self.change(|login| {
            new.host = std::mem::take(&mut login.host);
            login.clone_from(&new);
            Ok(())
        })?;
        crate::cloud::account_works();
        log::info!(
            "signed in with ChatGPT, and the plan may be used: {}",
            new.plan_allowed
        );
        Ok(new)
    }

    /// End the session, there and here. Returns whether the service has confirmed its part.
    pub fn sign_out(&self) -> Result<bool, LoginError> {
        self.change(|login| {
            let confirmed = login.refresh_token.is_empty() || self.revoke(login);
            login.sign_out();
            log::info!("signed out of ChatGPT, confirmed by the service: {confirmed}");
            Ok(confirmed)
        })
    }

    fn revoke(&self, login: &Login) -> bool {
        let once = || -> Result<u16, LoginError> {
            let net = Net::new()?;
            let about = net.get(&format!("{}{}", self.issuer, chatgpt::DISCOVERY))?;
            let address = about["revocation_endpoint"].as_str();
            // The token goes nowhere else.
            let address = address
                .filter(|it| it.starts_with(&format!("{}/", self.issuer)))
                .ok_or(LoginError::Unreachable)?;
            let fields = [
                ("token", login.refresh_token.as_str()),
                ("token_type_hint", "refresh_token"),
                ("client_id", &login.client_id),
            ];
            Ok(net.post(address, &fields)?.0)
        };
        for wait in [1, 2, 0] {
            match once() {
                Ok(200) => return true,
                Ok(status) if status < 500 => return false,
                _ => thread::sleep(Duration::from_secs(wait)),
            }
        }
        false
    }

    /// The account with an access token for a request. `refused` is one that the service has just refused, so that only
    /// a new one helps.
    pub async fn token(&self, refused: Option<&str>) -> Result<Login, LoginError> {
        let login = self.login()?;
        if !login.signed_in() {
            return Err(LoginError::SignedOut);
        }
        if !login.plan_allowed {
            return Err(LoginError::NotAllowed);
        }
        if refused.is_none() && login.left() > EARLY {
            return Ok(login);
        }
        let (this, stale) = (self.clone(), refused.map(String::from));
        // In a thread of its own, because it must end also if nobody waits for the answer any more: the
        // service has then replaced the token for the renewal.
        let renewal = thread::spawn(move || this.renew(stale.as_deref()));
        if refused.is_none() && login.left() > LAST {
            return Ok(login);
        }
        while !renewal.is_finished() {
            tokio::time::sleep(LOOK).await;
        }
        let login = renewal
            .join()
            .map_err(|_| LoginError::Broken("renewal"))??;
        if login.plan_allowed {
            Ok(login)
        } else {
            Err(LoginError::NotAllowed)
        }
    }

    fn renew(&self, stale: Option<&str>) -> Result<Login, LoginError> {
        self.change(|login| {
            // Another request, or another program, may have done something meanwhile.
            if !login.signed_in() {
                return Err(LoginError::SignedOut);
            }
            if login.left() > EARLY && stale != Some(&login.access_token) {
                return Ok(login.clone());
            }
            let (status, body) = Net::new()?.post(
                &format!("{}{}", self.issuer, chatgpt::TOKEN),
                &[
                    ("grant_type", "refresh_token"),
                    ("client_id", &login.client_id),
                    ("refresh_token", &login.refresh_token),
                    ("resource", chatgpt::RESOURCE),
                ],
            )?;
            if (400..500).contains(&status) && chatgpt::ends_session(&body) {
                log::warn!("the ChatGPT sign-in is over: {status}");
                login.sign_out();
                return Err(LoginError::SignedOut);
            }
            let answer = serde_json::from_str(&body).unwrap_or_default();
            if status != 200 || take_over(login, &answer).is_none() {
                log::warn!("the ChatGPT sign-in is not renewed: {status}");
                return Err(LoginError::Unreachable);
            }
            log::info!("the ChatGPT sign-in is renewed");
            Ok(login.clone())
        })
    }
}

/// A word for this account that tells nothing about it.
pub fn payer(login: &Login) -> String {
    let digest = digest::digest(&digest::SHA256, login.subject.as_bytes());
    let digest = &digest.as_ref()[..8];
    let digest: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    format!("account-{digest}")
}

/// The tokens and what comes with them, all at once or nothing.
fn take_over(login: &mut Login, answer: &Value) -> Option<()> {
    let access = answer["access_token"]
        .as_str()
        .filter(|it| !it.is_empty())?;
    let refresh = answer["refresh_token"]
        .as_str()
        .unwrap_or(&login.refresh_token);
    if refresh.is_empty() {
        return None;
    }
    (login.access_token, login.refresh_token) = (access.into(), refresh.into());
    login.expires = now() + answer["expires_in"].as_u64().unwrap_or(3600);
    if let Some(scopes) = answer["scope"].as_str() {
        login.plan_allowed = scopes.split(' ').any(|scope| scope == chatgpt::PLAN_SCOPE);
    }
    Some(())
}

fn now() -> u64 {
    let now = SystemTime::now().duration_since(UNIX_EPOCH);
    now.map_or(0, |now| now.as_secs())
}

/// 256 bits that nobody can guess.
fn random() -> Result<String, LoginError> {
    let mut bytes = [0; 32];
    rand::fill(&mut bytes).map_err(|_| LoginError::Broken("random numbers"))?;
    Ok(BASE64.encode(bytes))
}

/// A random name for this computer that tells nothing about it.
fn host() -> Result<String, LoginError> {
    let mut bytes = [0; 16];
    rand::fill(&mut bytes).map_err(|_| LoginError::Broken("random numbers"))?;
    // The marks of a UUID of version 4.
    bytes[6] = bytes[6] & 0x0f | 0x40;
    bytes[8] = bytes[8] & 0x3f | 0x80;
    let mut text = String::from("urn:uuid:");
    for (at, byte) in bytes.iter().enumerate() {
        if matches!(at, 4 | 6 | 8 | 10) {
            text.push('-');
        }
        text += &format!("{byte:02x}");
    }
    Ok(text)
}

fn encode(fields: &[(&str, &str)]) -> Result<String, LoginError> {
    let mut url = Url::parse("http://localhost").map_err(|_| LoginError::Broken("address"))?;
    url.query_pairs_mut().extend_pairs(fields);
    Ok(url.query().unwrap_or_default().into())
}

struct Net {
    client: reqwest::Client,
    runtime: tokio::runtime::Runtime,
}

impl Net {
    fn new() -> Result<Self, LoginError> {
        let client = crate::web::client()
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(15))
            // A token must not follow to another place.
            .redirect(Policy::none())
            .build();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build();
        match (client, runtime) {
            (Ok(client), Ok(runtime)) => Ok(Self { client, runtime }),
            _ => Err(LoginError::Broken("network")),
        }
    }

    fn send(&self, request: reqwest::RequestBuilder) -> Result<(u16, String), LoginError> {
        self.runtime
            .block_on(async {
                let answer = request.send().await?;
                Ok((answer.status().as_u16(), answer.text().await?))
            })
            .map_err(|error: reqwest::Error| {
                // Its text has the address, which is of no use here.
                let (connect, timeout) = (error.is_connect(), error.is_timeout());
                log::warn!("no answer of the sign-in service, no connection: {connect}, too slow: {timeout}");
                LoginError::Unreachable
            })
    }

    fn post(&self, url: &str, fields: &[(&str, &str)]) -> Result<(u16, String), LoginError> {
        let request = self.client.post(url);
        let request = request.header(CONTENT_TYPE, "application/x-www-form-urlencoded");
        self.send(request.body(encode(fields)?))
    }

    fn get(&self, url: &str) -> Result<Value, LoginError> {
        let (status, body) = self.send(self.client.get(url))?;
        let body = (status == 200).then(|| serde_json::from_str(&body).ok());
        body.flatten().ok_or(LoginError::Unreachable)
    }
}

/// What belongs to one try to sign in.
struct Attempt {
    state: String,
    nonce: String,
    verifier: String,
    redirect: String,
}

struct Who {
    subject: String,
    email: String,
}

/// Who the ID token is about, if OpenAI has signed it for this client and this attempt.
fn verify(token: &str, keys: &Value, issuer: &str, client_id: &str, nonce: &str) -> Option<Who> {
    let (signed, signature) = token.rsplit_once('.')?;
    let (header, claims) = signed.split_once('.')?;
    let part = |text| serde_json::from_slice::<Value>(&BASE64.decode(text).ok()?).ok();
    let (header, claims) = (part(header)?, part(claims)?);
    if header["alg"] != "RS256" || !header["kid"].is_string() {
        return None;
    }
    let mut keys = keys["keys"].as_array()?.iter();
    let key = keys.find(|key| key["kid"] == header["kid"] && key["kty"] == "RSA")?;
    let number = |name: &str| BASE64.decode(key[name].as_str()?).ok();
    let key = signature::RsaPublicKeyComponents {
        n: number("n")?,
        e: number("e")?,
    };
    let signature = BASE64.decode(signature).ok()?;
    let kind = &signature::RSA_PKCS1_2048_8192_SHA256;
    key.verify(kind, signed.as_bytes(), &signature).ok()?;
    let audience = &claims["aud"];
    let for_us = audience == client_id
        || audience
            .as_array()
            .is_some_and(|all| all.iter().any(|one| one == client_id));
    let valid = claims["iss"] == issuer
        && for_us
        && claims["nonce"] == nonce
        && claims["exp"].as_u64()? + SKEW > now();
    let subject = claims["sub"].as_str().filter(|it| !it.is_empty())?;
    valid.then(|| Who {
        subject: subject.into(),
        email: claims["email"].as_str().unwrap_or_default().into(),
    })
}

/// The browser has come back, and waits for a page.
struct Back {
    stream: TcpStream,
    code: Result<String, LoginError>,
    client_id: Option<String>,
}

/// Wait for the browser. Everything that does not know the state is turned away and changes nothing.
fn wait(listener: &TcpListener, state: &str, cancel: &Cancel) -> Result<Back, LoginError> {
    let broken = |_| LoginError::Broken("local address");
    listener.set_nonblocking(true).map_err(broken)?;
    let begin = Instant::now();
    loop {
        if cancel.cancelled() {
            return Err(LoginError::Cancelled);
        }
        if begin.elapsed() > PATIENCE {
            return Err(LoginError::TimedOut);
        }
        match listener.accept() {
            Ok((stream, _)) => {
                if let Some(back) = receive(stream, state) {
                    return Ok(back);
                }
            }
            // Nobody is there yet.
            Err(_) => thread::sleep(LOOK),
        }
    }
}

fn receive(mut stream: TcpStream, state: &str) -> Option<Back> {
    // On some systems it is like the listener.
    stream.set_nonblocking(false).ok()?;
    stream
        .set_read_timeout(Some(Duration::from_millis(500)))
        .ok()?;
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
    let (mut request, mut buffer) = (Vec::new(), [0; 4096]);
    let begin = Instant::now();
    // A browser also opens connections that it does not use.
    while !request.windows(4).any(|end| end == b"\r\n\r\n") {
        let count = stream.read(&mut buffer).ok().filter(|count| *count > 0)?;
        request.extend(&buffer[..count]);
        if request.len() > 32 * 1024 || begin.elapsed() > Duration::from_secs(2) {
            return None;
        }
    }
    let line = request.split(|byte| *byte == b'\r').next()?;
    let mut words = std::str::from_utf8(line).ok()?.split(' ');
    let (method, target) = (words.next()?, words.next()?);
    let url = Url::parse(&format!("http://localhost{target}")).ok();
    let url = url.filter(|url| method == "GET" && url.path() == chatgpt::CALLBACK);
    let Some(url) = url else {
        page(&mut stream, "404 Not Found", "");
        return None;
    };
    let field = |name: &str| {
        let mut fields = url.query_pairs();
        fields
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.into_owned())
    };
    if field("state").as_deref() != Some(state) {
        log::warn!("something else than the sign-in called the local address");
        page(&mut stream, "400 Bad Request", "");
        return None;
    }
    let code = match (field("error").as_deref(), field("code")) {
        (Some("access_denied"), _) => Err(LoginError::Denied),
        (None, Some(code)) if !code.is_empty() => Ok(code),
        _ => Err(LoginError::Broken("authorization")),
    };
    Some(Back {
        stream,
        code,
        client_id: field("client_id").filter(|id| !id.is_empty()),
    })
}

fn page(stream: &mut TcpStream, status: &str, text: &str) {
    let text = text.replace('&', "&amp;").replace('<', "&lt;");
    let body = format!(
        "<!doctype html><meta charset=utf-8><title>Mr Six</title>\
         <body style=\"font:18px system-ui;margin:20vh auto;max-width:32em;padding:0 1em\">{text}"
    );
    let _ = write!(
        stream,
        "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\n\
         Cache-Control: no-store\r\nReferrer-Policy: no-referrer\r\n\
         Content-Security-Policy: default-src 'none'; style-src 'unsafe-inline'\r\n\
         Connection: close\r\n\r\n{body}",
        body.len()
    );
}

impl Back {
    /// Tell the user in the browser how it went.
    fn reply(&mut self, result: Result<(), &LoginError>) {
        let text = match result {
            Ok(()) => tr!(
                "登录完成，可以关掉这个页面，回到 Mr Six。",
                "You’re signed in. Close this page and go back to Mr Six."
            ),
            Err(error) => error.to_string(),
        };
        page(&mut self.stream, "200 OK", &text);
    }
}
