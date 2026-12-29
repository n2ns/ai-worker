//! The whole way of a ChatGPT account against a made-up OpenAI on this computer.

use crate::{
    account::{Account, LoginError, payer},
    cloud::{Cloud, Failure, account_problem, account_works, plan_used_up},
    gate::Gate,
    relay::Relay,
};
use aws_lc_rs::{
    rand::SystemRandom,
    rsa::{KeyPair, KeySize},
    signature::{KeyPair as _, RSA_PKCS1_SHA256},
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD as BASE64};
use nexus_core::{Brain, Cancel, Delta, Message, Role, Tool, ToolCall};
use nexus_settings::{Login, Logins, Provider};
use reqwest::Url;
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    ops::Deref,
    path::PathBuf,
    sync::{Arc, LazyLock, Mutex, MutexGuard},
    thread,
    time::{Duration, Instant},
};

/// Making one takes a while.
static KEY: LazyLock<KeyPair> = LazyLock::new(|| KeyPair::generate(KeySize::Rsa2048).unwrap());
/// Whether the plan is used up is the same for the whole program.
static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());

#[derive(Clone, Debug)]
struct Request {
    line: String,
    head: String,
    body: String,
}

impl Request {
    fn form(&self) -> HashMap<String, String> {
        let url = Url::parse(&format!("http://localhost?{}", self.body)).unwrap();
        url.query_pairs().into_owned().collect()
    }
}

type Answer = Box<dyn Fn(&OpenAi, &Request) -> (u16, String) + Send + Sync>;

/// A made-up OpenAI, and what the settings keep.
struct OpenAi {
    issuer: String,
    folder: PathBuf,
    requests: Mutex<Vec<Request>>,
    /// Taken for the next requests with this in their first line, instead of the usual answer.
    next: Mutex<Vec<(&'static str, Answer)>>,
    /// Of the last page in the browser.
    nonce: Mutex<String>,
}

/// While a test has this, the others wait.
struct Alone {
    openai: Arc<OpenAi>,
    _others: MutexGuard<'static, ()>,
}

impl Deref for Alone {
    type Target = OpenAi;

    fn deref(&self) -> &OpenAi {
        &self.openai
    }
}

fn part(value: &Value) -> String {
    BASE64.encode(value.to_string())
}

fn sign(claims: &Value) -> String {
    let signed = format!(
        "{}.{}",
        part(&json!({"alg": "RS256", "kid": "one"})),
        part(claims)
    );
    let mut signature = vec![0; KEY.public_modulus_len()];
    KEY.sign(
        &RSA_PKCS1_SHA256,
        &SystemRandom::new(),
        signed.as_bytes(),
        &mut signature,
    )
    .unwrap();
    format!("{signed}.{}", BASE64.encode(signature))
}

impl OpenAi {
    fn start(name: &str) -> Alone {
        let others = ONE_AT_A_TIME.lock().unwrap_or_else(|it| it.into_inner());
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let folder = std::env::temp_dir().join(format!("nexus-plan-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&folder);
        let this = Arc::new(Self {
            issuer: format!("http://{}", listener.local_addr().unwrap()),
            folder,
            requests: Mutex::default(),
            next: Mutex::default(),
            nonce: Mutex::default(),
        });
        let service = Arc::downgrade(&this);
        let alone = Alone {
            openai: this,
            _others: others,
        };
        thread::spawn(move || {
            for stream in listener.incoming() {
                let Some(service) = service.upgrade() else {
                    return;
                };
                service.serve(stream.unwrap());
            }
        });
        alone
    }

    fn serve(&self, mut stream: TcpStream) {
        let (mut bytes, mut buffer) = (Vec::new(), [0; 4096]);
        let request = loop {
            let count = stream.read(&mut buffer).unwrap_or(0);
            if count == 0 {
                return;
            }
            bytes.extend(&buffer[..count]);
            let text = String::from_utf8_lossy(&bytes);
            let Some((head, body)) = text.split_once("\r\n\r\n") else {
                continue;
            };
            let head = head.to_lowercase();
            let size = head
                .lines()
                .find_map(|line| line.strip_prefix("content-length: "));
            if body.len() >= size.map_or(0, |size| size.parse().unwrap()) {
                let line = text.lines().next().unwrap().to_string();
                let body = body.into();
                break Request { line, head, body };
            }
        };
        self.requests.lock().unwrap().push(request.clone());
        let answer = {
            let mut next = self.next.lock().unwrap();
            let at = next
                .iter()
                .position(|(line, _)| request.line.contains(line));
            at.map(|at| next.remove(at).1)
        };
        let (status, body) = answer.map_or_else(|| self.usual(&request), |it| it(self, &request));
        let _ = write!(
            stream,
            "HTTP/1.1 {status} X\r\nConnection: close\r\n\r\n{body}"
        );
    }

    fn usual(&self, request: &Request) -> (u16, String) {
        let path = request.line.split(' ').nth(1).unwrap();
        let answer = match path {
            "/api/accounts/oauth/token" => {
                let form = request.form();
                let mut answer = json!({
                    "access_token": "access-1", "refresh_token": "refresh-1", "expires_in": 3600,
                    "scope": "openid chatgpt.tokens.use.direct offline_access",
                });
                if form["grant_type"] == "refresh_token" {
                    answer["access_token"] = json!(format!("new-{}", form["refresh_token"]));
                    answer["refresh_token"] = json!(format!("{}+", form["refresh_token"]));
                } else {
                    answer["id_token"] = json!(sign(&self.claims()));
                }
                answer
            }
            "/.well-known/jwks.json" => {
                let key = KEY.public_key();
                let number = |bytes: &[u8]| BASE64.encode(bytes);
                json!({"keys": [{"kid": "one", "kty": "RSA",
                    "n": number(key.modulus().big_endian_without_leading_zero()),
                    "e": number(key.exponent().big_endian_without_leading_zero())}]})
            }
            "/.well-known/openid-configuration" => {
                json!({"revocation_endpoint": format!("{}/revoke", self.issuer)})
            }
            "/revoke" => json!({}),
            "/v1/responses" => return (200, says("在")),
            _ => return (404, String::new()),
        };
        (200, answer.to_string())
    }

    fn claims(&self) -> Value {
        json!({"iss": self.issuer, "aud": "client-1", "exp": 9_999_999_999_u64, "sub": "somebody",
            "email": "a@example.com", "nonce": *self.nonce.lock().unwrap()})
    }

    fn next(
        &self,
        line: &'static str,
        answer: impl Fn(&Self, &Request) -> (u16, String) + Send + Sync + 'static,
    ) {
        self.next.lock().unwrap().push((line, Box::new(answer)));
    }

    fn logins(&self) -> Logins {
        Logins::in_file(&self.folder.join("config.json"))
    }

    fn account(&self) -> Account {
        Account::for_test(self.logins(), self.issuer.clone())
    }

    /// As after a sign-in, with an access token for this many seconds.
    fn signed_in(&self, seconds: u64) -> Login {
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
        let login = Login {
            host: "urn:uuid:1".into(),
            client_id: "client-1".into(),
            subject: "somebody".into(),
            email: "a@example.com".into(),
            id_token: "id-0".into(),
            access_token: "access-0".into(),
            refresh_token: "refresh-0".into(),
            expires: now.unwrap().as_secs() + seconds,
            plan_allowed: true,
            since: 1,
        };
        self.logins().save(&login).unwrap();
        login
    }

    fn sent(&self, line: &str) -> Vec<Request> {
        let requests = self.requests.lock().unwrap();
        let sent = requests
            .iter()
            .filter(|request| request.line.contains(line));
        sent.cloned().collect()
    }

    fn cloud(&self) -> Cloud {
        let provider = Provider {
            name: "ChatGPT".into(),
            base_url: "https://api.openai.com/v1".into(),
            model: "gpt-6-luna".into(),
            // It must never be used.
            api_key: "sk-paid".into(),
            plan: true,
            ..Provider::default()
        };
        Cloud::for_plan_test(provider, self.account(), format!("{}/v1", self.issuer))
    }

    fn ask(&self, messages: &[Message], tools: &[Tool]) -> (Result<bool, Failure>, Vec<Delta>) {
        let mut said = Vec::new();
        let result = self
            .cloud()
            .ask(messages, tools, &Cancel::default(), &mut |delta| {
                said.push(delta)
            });
        (result, said)
    }

    /// Sign in like a user whose browser changes the way back like this.
    fn sign_in(&self, other: bool, back: impl Fn(&mut Url)) -> (Result<Login, LoginError>, Url) {
        let mut page = None;
        let browser = Mutex::new(None);
        let result = self.account().sign_in(
            other,
            |url| {
                let url = Url::parse(url).unwrap();
                let field = |name: &str| {
                    let mut fields = url.query_pairs();
                    fields.find(|(key, _)| key == name).unwrap().1.into_owned()
                };
                *self.nonce.lock().unwrap() = field("nonce");
                let mut to = Url::parse(&field("redirect_uri")).unwrap();
                to.query_pairs_mut()
                    .append_pair("code", "code-1")
                    .append_pair("state", &field("state"))
                    .append_pair("client_id", "client-1");
                back(&mut to);
                page = Some(url);
                *browser.lock().unwrap() = Some(thread::spawn(move || visit(&to)));
                Ok(())
            },
            &Cancel::default(),
        );
        let shown = browser.into_inner().unwrap().unwrap().join().unwrap();
        assert!(shown.starts_with("HTTP/1.1 200"), "{shown}");
        assert!(!shown.contains("code-1") && !shown.contains("access-"));
        (result, page.unwrap())
    }
}

impl Drop for OpenAi {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.folder);
    }
}

fn visit(url: &Url) -> String {
    let mut stream = TcpStream::connect(("127.0.0.1", url.port().unwrap())).unwrap();
    let target = url
        .as_str()
        .split_once(&url.port().unwrap().to_string())
        .unwrap()
        .1;
    write!(stream, "GET {target} HTTP/1.1\r\nHost: x\r\n\r\n").unwrap();
    let mut answer = String::new();
    let _ = stream.read_to_string(&mut answer);
    answer
}

fn events(events: &[Value]) -> String {
    let line = |event: &Value| format!("event: x\ndata: {event}\n\n");
    events.iter().map(line).collect()
}

fn word(text: &str) -> Value {
    json!({"type": "response.output_text.delta", "delta": text})
}

fn says(text: &str) -> String {
    events(&[
        word(text),
        json!({"type": "response.completed", "response": {}}),
    ])
}

fn fields(url: &Url) -> HashMap<String, String> {
    url.query_pairs().into_owned().collect()
}

#[test]
fn signs_in_and_later_again_with_the_same_client() {
    let openai = OpenAi::start("sign-in");
    let (login, page) = openai.sign_in(false, |_| {});
    let login = login.unwrap();
    assert!(login.pays() && login.left() > 3500);
    assert_eq!(
        (&*login.client_id, &*login.email),
        ("client-1", "a@example.com")
    );
    assert_eq!(openai.logins().load().unwrap(), login);
    let asked = fields(&page);
    assert_eq!(page.path(), "/api/accounts/authorize");
    for (name, value) in [
        ("client_id", "dynamic_agent_client"),
        ("agent_name_hint", "Mr Six"),
        ("ext_agent_host_id", &login.host),
        ("response_type", "code"),
        ("resource", "https://api.openai.com/v1"),
        ("code_challenge_method", "S256"),
    ] {
        assert_eq!(asked[name], value, "{name}");
    }
    assert!(asked["scope"].contains("chatgpt.tokens.use.direct"));
    assert!(asked["redirect_uri"].starts_with("http://127.0.0.1:"));
    assert!(asked["redirect_uri"].ends_with("/auth/callback"));
    assert!(login.host.starts_with("urn:uuid:") && login.host.len() == 45);
    let form = openai.sent("/token")[0].form();
    assert_eq!(
        (&*form["client_id"], &*form["code"]),
        ("client-1", "code-1")
    );
    assert_eq!(form["redirect_uri"], asked["redirect_uri"]);
    let digest =
        aws_lc_rs::digest::digest(&aws_lc_rs::digest::SHA256, form["code_verifier"].as_bytes());
    assert_eq!(BASE64.encode(digest), asked["code_challenge"]);

    // Signing out ends the session there too, and only the way back stays.
    assert_eq!(openai.account().sign_out(), Ok(true));
    let form = openai.sent("/revoke")[0].form();
    assert_eq!(
        (&*form["token"], &*form["client_id"]),
        ("refresh-1", "client-1")
    );
    let kept = openai.logins().load().unwrap();
    assert!(!kept.signed_in() && kept.access_token.is_empty() && kept.id_token.is_empty());
    let (again, page) = openai.sign_in(false, |_| {});
    assert!(again.unwrap().pays());
    let asked = fields(&page);
    assert_eq!(
        (&*asked["client_id"], &asked["ext_agent_host_id"]),
        ("client-1", &login.host)
    );
    assert_eq!(asked["login_hint"], "a@example.com");
    assert!(!asked.contains_key("agent_name_hint") && !asked.contains_key("id_token_hint"));

    openai.account().sign_out().unwrap();
    let (_, page) = openai.sign_in(true, |_| {});
    assert_eq!(fields(&page)["client_id"], "dynamic_agent_client");
}

#[test]
fn only_a_genuine_way_back_counts() {
    let openai = OpenAi::start("way-back");
    // No code is exchanged after a no.
    let (result, _) = openai.sign_in(false, |url| {
        url.query_pairs_mut().append_pair("error", "access_denied");
    });
    assert_eq!(result, Err(LoginError::Denied));
    let (result, _) = openai.sign_in(false, |url| {
        let state = fields(url)["state"].clone();
        url.query_pairs_mut()
            .clear()
            .append_pair("state", &state)
            .append_pair("code", "c");
    });
    assert_eq!(result, Err(LoginError::Broken("client id")));
    assert!(openai.sent("/token").is_empty());

    // Others who call the address are turned away, and the user can still finish.
    let (result, _) = openai.sign_in(false, |url| {
        let mut wrong = url.clone();
        wrong
            .query_pairs_mut()
            .clear()
            .append_pair("state", "guess")
            .append_pair("code", "c");
        let mut other = url.clone();
        other.set_path("/callback");
        let _idle = TcpStream::connect(("127.0.0.1", url.port().unwrap())).unwrap();
        thread::spawn(move || assert!(visit(&wrong).starts_with("HTTP/1.1 400")));
        thread::spawn(move || assert!(visit(&other).starts_with("HTTP/1.1 404")));
        thread::sleep(Duration::from_millis(50));
    });
    assert!(result.unwrap().pays());

    // A known client does not become another one.
    let (result, _) = openai.sign_in(false, |url| {
        let state = fields(url)["state"].clone();
        let mut pairs = url.query_pairs_mut();
        pairs.clear().append_pair("state", &state);
        pairs
            .append_pair("code", "c")
            .append_pair("client_id", "client-2");
    });
    assert_eq!(result, Err(LoginError::OtherAccount));
}

#[test]
fn an_id_token_has_to_be_genuine() {
    let openai = OpenAi::start("id-token");
    type Change = fn(&mut Value);
    let changes: [Change; 5] = [
        |claims| claims["nonce"] = json!("old"),
        |claims| claims["aud"] = json!("another client"),
        |claims| claims["iss"] = json!("https://example.com"),
        |claims| claims["exp"] = json!(1000),
        |claims| claims["sub"] = json!(""),
    ];
    let give = |token: String| {
        (
            200,
            json!({"access_token": "a", "refresh_token": "r", "id_token": token,
            "scope": "chatgpt.tokens.use.direct"})
            .to_string(),
        )
    };
    for change in changes {
        openai.next("/token", move |openai, _| {
            let mut claims = openai.claims();
            change(&mut claims);
            give(sign(&claims))
        });
        let (result, _) = openai.sign_in(false, |_| {});
        assert_eq!(result, Err(LoginError::Broken("ID token")));
    }
    // Changed after it was signed, or not signed at all.
    openai.next("/token", move |openai, _| {
        let token = sign(&openai.claims());
        let mut parts: Vec<_> = token.split('.').map(String::from).collect();
        let mut claims = openai.claims();
        claims["sub"] = json!("somebody else");
        parts[1] = part(&claims);
        give(parts.join("."))
    });
    assert!(openai.sign_in(false, |_| {}).0.is_err());
    openai.next("/token", move |openai, _| {
        give(format!(
            "{}.{}.",
            part(&json!({"alg": "none", "kid": "one"})),
            part(&openai.claims())
        ))
    });
    assert!(openai.sign_in(false, |_| {}).0.is_err());
    assert!(!openai.logins().load().unwrap().signed_in());

    // The client that was registered is used again after a failure.
    openai.next("/token", |_, _| {
        (400, r#"{"error":"invalid_grant"}"#.into())
    });
    assert!(openai.sign_in(true, |_| {}).0.is_err());
    let (_, page) = openai.sign_in(false, |_| {});
    assert_eq!(fields(&page)["client_id"], "client-1");
}

#[test]
fn without_the_plan_he_is_signed_in_but_asks_nothing() {
    let openai = OpenAi::start("no-plan");
    openai.next("/token", |openai, _| {
        let id = sign(&openai.claims());
        (
            200,
            json!({"access_token": "a", "refresh_token": "r", "id_token": id,
            "scope": "openid email"})
            .to_string(),
        )
    });
    let login = openai.sign_in(false, |_| {}).0.unwrap();
    assert!(login.signed_in() && !login.pays());
    let failure = openai.ask(&[], &[]).0.err().unwrap();
    assert_eq!(
        failure.error.to_string(),
        LoginError::NotAllowed.to_string()
    );
    assert!(openai.sent("/v1/").is_empty());
    let (login, page) = openai.sign_in(false, |_| {});
    assert_eq!(fields(&page)["prompt"], "consent");
    assert!(login.unwrap().pays());
}

#[test]
fn signing_in_can_be_cancelled() {
    let openai = OpenAi::start("cancel");
    let cancel = Cancel::default();
    let signal = cancel.clone();
    let begin = Instant::now();
    let result = openai.account().sign_in(
        false,
        |_| {
            signal.cancel();
            Ok(())
        },
        &cancel,
    );
    assert_eq!(result, Err(LoginError::Cancelled));
    assert!(begin.elapsed() < Duration::from_secs(5));
}

#[test]
fn asks_with_the_plan_and_never_with_the_key() {
    let openai = OpenAi::start("ask");
    openai.signed_in(3600);
    let message = |role, content: &str, tool| Message {
        role,
        content: content.into(),
        tool,
        images: Vec::new(),
        joined: false,
    };
    let call = ToolCall {
        id: "of another service".into(),
        name: "run_task".into(),
        arguments: json!({"task": "read"}),
    };
    let history = [
        message(Role::System, "你是老六", None),
        message(Role::User, "你好", None),
        message(Role::Assistant, "交给后台了", Some(call)),
    ];
    let (result, said) = openai.ask(&history, &[]);
    assert!(result.is_ok_and(|said| said));
    assert_eq!(said, [Delta::Text("在".into())]);
    let requests = openai.sent("/v1/");
    assert_eq!(requests.len(), 1);
    assert!(requests[0].line.starts_with("POST /v1/responses "));
    assert!(requests[0].head.contains("authorization: bearer access-0"));
    assert!(!format!("{requests:?}").contains("sk-paid"));
    let body: Value = serde_json::from_str(&requests[0].body).unwrap();
    assert_eq!(
        body,
        json!({"model": "gpt-6-luna", "store": false, "stream": true,
        "reasoning": {"effort": "none"},
        "input": [
            {"role": "developer", "content": "你是老六"},
            {"role": "user", "content": "你好"},
            {"type": "function_call", "call_id": "call00002", "namespace": "mr_six",
                "name": "run_task", "arguments": "{\"task\":\"read\"}"},
            {"type": "function_call_output", "call_id": "call00002", "output": "交给后台了"},
        ]})
    );
}

#[test]
fn calls_tools_only_after_a_complete_answer() {
    let openai = OpenAi::start("tools");
    openai.signed_in(3600);
    let tools = [Tool {
        name: "run_task".into(),
        description: "what it does".into(),
        parameters: json!({"type": "object"}),
    }];
    let calls = || {
        vec![
            word("好"),
            json!({"type": "response.output_item.added", "item": {"type": "function_call"}}),
            json!({"type": "response.function_call_arguments.delta", "delta": "{"}),
            json!({"type": "response.output_item.done", "item": {"type": "function_call",
                "id": "fc_1", "call_id": "call_1", "namespace": "mr_six", "name": "run_task",
                "arguments": "{\"task\":\"列出目录\"}", "status": "completed"}}),
        ]
    };
    openai.next("/v1/responses", move |_, _| {
        let mut all = calls();
        all.push(json!({"type": "response.completed"}));
        (200, events(&all))
    });
    let (result, said) = openai.ask(&[], &tools);
    assert!(result.is_ok());
    let expected = ToolCall {
        id: "call_1".into(),
        name: "run_task".into(),
        arguments: json!({"task": "列出目录"}),
    };
    assert_eq!(said, [Delta::Text("好".into()), Delta::Call(expected)]);
    let body: Value = serde_json::from_str(&openai.sent("/v1/")[0].body).unwrap();
    assert_eq!(body["tools"][0]["type"], "namespace");
    assert_eq!(
        body["tools"][0]["tools"][0],
        json!({"type": "function", "name": "run_task", "description": "what it does",
            "parameters": {"type": "object"}, "strict": false})
    );
    for end in [
        json!({"type": "response.incomplete"}),
        json!({"type": "ping"}),
    ] {
        openai.next("/v1/responses", move |_, _| {
            let mut all = calls();
            all.push(end.clone());
            (200, events(&all))
        });
        let (result, said) = openai.ask(&[], &tools);
        assert!(result.is_err_and(|failure| failure.begun));
        assert_eq!(said, [Delta::Text("好".into())]);
    }
}

#[test]
fn a_used_up_plan_is_busy_and_told_in_plain_words() {
    let openai = OpenAi::start("limit");
    openai.signed_in(3600);
    let error = json!({"message": "words of the service",
        "code": "subscription_sharing_usage_limit_exceeded"});
    let early = json!({"error": error}).to_string();
    openai.next("/v1/responses", move |_, _| (429, early.clone()));
    // Or only after the stream has begun.
    let late = events(&[json!({"type": "response.failed", "response": {"error": error}})]);
    openai.next("/v1/responses", move |_, _| (200, late.clone()));
    for _ in 0..2 {
        let failure = openai.ask(&[], &[]).0.err().unwrap();
        assert!(failure.busy && !failure.begun && plan_used_up());
        assert_eq!(failure.wait, Some(Duration::from_secs(15 * 60)));
        let text = failure.error.to_string();
        assert!(
            text.contains("https://chatgpt.com/settings/usage"),
            "{text}"
        );
        assert!(!text.contains("words of the service"));
        assert!(failure.reason.contains("UsedUp"));
    }
    // It works again, so the note goes away.
    assert!(openai.ask(&[], &[]).0.is_ok());
    assert!(!plan_used_up());
    assert!(!format!("{:?}", openai.sent("")).contains("sk-paid"));
    // Another problem keeps its words, but never a token.
    openai.next("/v1/responses", |_, _| {
        (400, r#"{"detail":"bad access-0"}"#.into())
    });
    let failure = openai.ask(&[], &[]).0.err().unwrap();
    assert!(!failure.busy);
    assert!(
        failure.error.to_string().ends_with("bad ***"),
        "{}",
        failure.error
    );
}

#[test]
fn after_a_429_only_the_one_who_pays_waits() {
    let openai = OpenAi::start("payers");
    let mut login = openai.signed_in(3600);
    let directory = openai.folder.join("gate");
    let ask = |cloud: Cloud| {
        let gate = Gate::for_test(directory.clone(), Duration::from_millis(20));
        let cloud = cloud.with_gate(gate);
        cloud
            .ask(&[], &[], &Cancel::default(), &mut |_| ())
            .map_err(|failure| failure.busy)
    };
    let key = |key: &str| {
        let provider = Provider {
            base_url: format!("{}/v1", openai.issuer),
            model: "m".into(),
            api_key: key.into(),
            ..Provider::default()
        };
        Cloud::new(provider).unwrap()
    };
    openai.next("/v1/responses", |_, _| (429, "{}".into()));
    assert_eq!(ask(openai.cloud()), Err(true));
    // Nothing is sent for this account any more, but for the keys and for another account.
    assert_eq!(ask(openai.cloud()), Err(true));
    assert_eq!(openai.sent("/v1/responses").len(), 1);
    let said = r#"data: {"choices":[{"delta":{"content":"在"},"finish_reason":"stop"}]}"#;
    openai.next("/chat/completions", move |_, _| {
        (200, format!("{said}\n\ndata: [DONE]\n\n"))
    });
    assert_eq!(ask(key("sk-one")), Ok(true));
    login.subject = "somebody else".into();
    openai.logins().save(&login).unwrap();
    assert_eq!(ask(openai.cloud()), Ok(true));
    // All keys wait together.
    openai.next("/chat/completions", |_, _| (429, "{}".into()));
    for name in ["sk-one", "sk-two"] {
        assert_eq!(ask(key(name)), Err(true));
    }
    assert_eq!(openai.sent("/chat/completions").len(), 2);
    assert_eq!(ask(openai.cloud()), Ok(true));
    // The file is for all programs, so it tells nothing about anybody.
    for file in std::fs::read_dir(&directory).unwrap() {
        let file = file.unwrap();
        let text = std::fs::read_to_string(file.path()).unwrap();
        let text = format!("{:?} {text}", file.file_name());
        for secret in ["sk-", "access-", "refresh-", "example.com", "somebody"] {
            assert!(!text.contains(secret), "{text}");
        }
    }
}

#[test]
fn a_429_within_an_answer_counts_as_one_more_in_a_row() {
    let openai = OpenAi::start("late-429");
    let login = openai.signed_in(3600);
    let gate = || Gate::for_test(openai.folder.join("gate"), Duration::from_millis(20));
    gate().refused(&payer(&login), Some(Duration::ZERO));
    let error = json!({"message": "x", "code": "rate_limit_exceeded"});
    let late = events(&[json!({"type": "response.failed", "response": {"error": error}})]);
    openai.next("/v1/responses", move |_, _| (200, late.clone()));
    let cloud = openai.cloud().with_gate(gate());
    let failure = cloud.ask(&[], &[], &Cancel::default(), &mut |_| ());
    assert_eq!(failure.err().unwrap().wait, Some(Duration::from_secs(60)));
}

#[test]
fn renews_the_tokens_by_itself_and_only_once() {
    let openai = OpenAi::start("renew");
    openai.signed_in(0);
    // The token for the renewal works only once, so they must not all use it.
    let service = &*openai;
    thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(|| assert!(service.ask(&[], &[]).0.is_ok()));
        }
    });
    let renewals = openai.sent("/token");
    assert_eq!(renewals.len(), 1);
    let form = renewals[0].form();
    assert_eq!(
        (&*form["refresh_token"], &*form["client_id"]),
        ("refresh-0", "client-1")
    );
    assert!(!form.contains_key("scope"));
    for request in openai.sent("/v1/") {
        assert!(request.head.contains("bearer new-refresh-0"));
    }
    let kept = openai.logins().load().unwrap();
    assert_eq!(kept.refresh_token, "refresh-0+");

    // Shortly before the end, the old one is still used.
    openai.signed_in(120);
    assert!(openai.ask(&[], &[]).0.is_ok());
    assert!(
        openai
            .sent("/v1/")
            .last()
            .unwrap()
            .head
            .contains("bearer access-0")
    );
    let begin = Instant::now();
    while openai.logins().load().unwrap().refresh_token != "refresh-0+" {
        assert!(begin.elapsed() < Duration::from_secs(5));
        thread::sleep(Duration::from_millis(20));
    }

    // One that the service refuses is renewed at once, but only one time.
    openai.signed_in(3600);
    openai.next("/v1/responses", |_, _| (401, r#"{"detail":"no"}"#.into()));
    let before = openai.sent("/v1/").len();
    assert!(openai.ask(&[], &[]).0.is_ok());
    assert_eq!(openai.sent("/v1/").len(), before + 2);
    assert!(
        openai
            .sent("/v1/")
            .last()
            .unwrap()
            .head
            .contains("bearer new-refresh-0")
    );
    for _ in 0..2 {
        openai.next("/v1/responses", |_, _| (401, r#"{"detail":"no"}"#.into()));
    }
    assert!(openai.ask(&[], &[]).0.is_err());
    assert!(openai.logins().load().unwrap().signed_in());
}

#[test]
fn a_refused_renewal_asks_to_sign_in_again_and_a_broken_one_does_not() {
    let openai = OpenAi::start("refused");
    let login = openai.signed_in(0);
    openai.next("/token", |_, _| (502, "bad gateway".into()));
    let failure = openai.ask(&[], &[]).0.err().unwrap();
    assert_eq!(
        failure.error.to_string(),
        LoginError::Unreachable.to_string()
    );
    assert_eq!(openai.logins().load().unwrap(), login);

    openai.next("/token", |_, _| {
        (400, r#"{"error":"invalid_grant"}"#.into())
    });
    for _ in 0..2 {
        let failure = openai.ask(&[], &[]).0.err().unwrap();
        assert_eq!(failure.error.to_string(), LoginError::SignedOut.to_string());
        assert!(!failure.busy);
    }
    // Nothing more is asked after that, and the way back stays.
    assert_eq!(openai.sent("/token").len(), 2);
    assert!(openai.sent("/v1/").is_empty());
    let kept = openai.logins().load().unwrap();
    assert!(!kept.signed_in());
    assert_eq!((kept.client_id, kept.host), (login.client_id, login.host));
}

#[test]
fn another_provider_takes_over_and_the_user_is_told_once() {
    let openai = OpenAi::start("relay");
    account_works();
    let limit = json!({"error": {"code": "subscription_sharing_usage_limit_exceeded"}}).to_string();
    let other = || {
        Cloud::new(Provider {
            base_url: format!("{}/other", openai.issuer),
            ..Provider::default()
        })
        .unwrap()
    };
    let answer = |relay: &Relay| {
        openai.next("/other/chat/completions", |_, _| {
            let word = json!({"choices": [{"delta": {"content": "二"}, "finish_reason": "stop"}]});
            (200, format!("data: {word}\n\ndata: [DONE]\n\n"))
        });
        let mut said = Vec::new();
        let result = relay.answer(&[], &[], &Cancel::default(), &mut |delta| said.push(delta));
        result.unwrap();
        assert_eq!(said, [Delta::Text("二".into())]);
    };
    openai.signed_in(3600);
    openai.next("/v1/responses", move |_, _| (429, limit.clone()));
    let relay = Relay::for_test(vec![openai.cloud(), other()]);
    // The second time, the plan is left alone.
    answer(&relay);
    answer(&relay);
    assert_eq!(openai.sent("/v1/responses").len(), 1);
    assert!(
        account_problem()
            .unwrap()
            .contains("chatgpt.com/settings/usage")
    );
    assert_eq!(account_problem(), None);

    openai.signed_in(0);
    openai.next("/token", |_, _| {
        (400, r#"{"error":"invalid_grant"}"#.into())
    });
    for _ in 0..2 {
        answer(&Relay::for_test(vec![openai.cloud(), other()]));
    }
    assert_eq!(account_problem(), Some(LoginError::SignedOut.to_string()));
    assert_eq!(account_problem(), None);
    assert!(!format!("{:?}", openai.sent("")).contains("sk-paid"));
    account_works();
}

#[test]
fn lists_the_models_of_the_account() {
    let openai = OpenAi::start("models");
    openai.signed_in(3600);
    openai.next("GET /v1/models ", |_, request| {
        assert!(request.head.contains("bearer access-0"));
        (
            200,
            json!({"models": [
                {"slug": "gpt-b", "display_name": "B", "visibility": "list"},
                {"slug": "gpt-hidden", "visibility": "hide"},
                {"slug": "gpt-a", "display_name": "A", "visibility": "list"},
            ]})
            .to_string(),
        )
    });
    assert_eq!(openai.cloud().models().unwrap(), ["gpt-b", "gpt-a"]);
}

#[test]
fn renews_a_refused_token_once_to_list_the_models() {
    let openai = OpenAi::start("models-401");
    openai.signed_in(3600);
    let list = r#"{"models": [{"slug": "gpt-b", "visibility": "list"}]}"#;
    openai.next("GET /v1/models ", |_, _| (401, "{}".into()));
    openai.next("GET /v1/models ", move |_, request| {
        assert!(request.head.contains("bearer new-refresh-0"));
        (200, list.into())
    });
    assert_eq!(openai.cloud().models().unwrap(), ["gpt-b"]);
    assert_eq!(openai.sent("/token").len(), 1);
    for _ in 0..2 {
        openai.next("GET /v1/models ", |_, _| (401, "{}".into()));
    }
    assert!(openai.cloud().models().is_err());
    assert_eq!(openai.sent("GET /v1/models ").len(), 4);
}

#[test]
fn signing_out_works_without_the_service_and_says_so() {
    let openai = OpenAi::start("sign-out");
    openai.signed_in(3600);
    // Another address must not get the token.
    openai.next("openid-configuration", |_, _| {
        (
            200,
            json!({"revocation_endpoint": "https://example.com/revoke"}).to_string(),
        )
    });
    openai.next("openid-configuration", |_, _| (500, String::new()));
    openai.next("openid-configuration", |_, _| (500, String::new()));
    assert_eq!(openai.account().sign_out(), Ok(false));
    assert!(openai.sent("/revoke").is_empty());
    assert!(!openai.logins().load().unwrap().signed_in());
}

#[test]
fn the_account_goes_to_no_other_address() {
    let provider = Provider {
        base_url: "https://example.com/v1".into(),
        plan: true,
        api_key: "sk-paid".into(),
        ..Provider::default()
    };
    assert!(Cloud::new(provider).is_err());
}
