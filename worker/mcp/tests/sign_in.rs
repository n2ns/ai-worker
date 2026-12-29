//! The sign-in to a server elsewhere, with a made-up one on this computer that also gives the tokens.
//! The test is the browser.

use axum::{
    Router,
    extract::{Request, State},
    http::{HeaderMap, StatusCode, header},
    middleware::{Next, from_fn_with_state},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use base64::{Engine, engine::general_purpose};
use nexus_core::{Cancel, Toolbox};
use nexus_mcp::{Servers, Status};
use nexus_settings::{SignIns, ToolServer};
use reqwest::Url;
use rmcp::{
    ErrorData, RoleServer, ServerHandler,
    model::{
        CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, ListToolsResult,
        PaginatedRequestParams, ServerCapabilities, ServerConfig, Tool,
    },
    service::RequestContext,
    transport::streamable_http_server::{
        StreamableHttpService, session::local::LocalSessionManager,
    },
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, HashMap},
    env, fs,
    io::{Read, Write},
    net::TcpStream,
    path::PathBuf,
    sync::{
        Arc, Mutex, Once,
        mpsc::{Receiver, channel},
    },
    thread,
    time::{Duration, Instant},
};
use tokio::{net::TcpListener, runtime::Runtime};

#[derive(Clone)]
struct Echo;

impl ServerHandler for Echo {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
    }

    async fn list_tools(
        &self,
        _: Option<PaginatedRequestParams>,
        _: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        let schema = json!({"type": "object"}).as_object().unwrap().clone();
        let tool = Tool::new("echo", "says it again", schema);
        Ok(ListToolsResult::with_all_items(vec![tool]))
    }

    async fn call_tool(
        &self,
        _: CallToolRequestParams,
        _: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        Ok(CallToolResult::success(vec![ContentBlock::text("echo")]).into())
    }
}

/// What the made-up server knows. Everything that nobody else may see has `secret` in it.
#[derive(Default)]
struct Book {
    origin: String,
    /// For how many seconds a token works.
    lasts: u64,
    /// A program gets a secret, too.
    confidential: bool,
    redirect: String,
    /// From the page that the browser has opened.
    challenge: String,
    given: usize,
    access: Option<(String, Instant)>,
    renewal: Option<String>,
    renewed: usize,
    /// Only the refusal of a POST says where to read about the sign-in, which is at another address
    /// than usual.
    hidden: bool,
    /// It wants no sign-in any more, and tells nothing about one.
    free: bool,
    /// Everything answers with this.
    down: Option<StatusCode>,
    /// Instead of the usual addresses.
    authorize: Option<String>,
    token: Option<String>,
    register: Option<String>,
    /// How a registration is refused.
    refuses: Option<StatusCode>,
}

type Shared = Arc<Mutex<Book>>;

impl Book {
    fn tokens(&mut self) -> Response {
        self.given += 1;
        let (access, renewal) = (
            format!("secret-access-{}", self.given),
            format!("secret-renewal-{}", self.given),
        );
        let end = Instant::now() + Duration::from_secs(self.lasts);
        self.access = Some((access.clone(), end));
        self.renewal = Some(renewal.clone());
        answer(json!({
            "access_token": access, "refresh_token": renewal,
            "token_type": "Bearer", "expires_in": self.lasts
        }))
    }
}

fn answer(body: Value) -> Response {
    (
        [(header::CONTENT_TYPE, "application/json")],
        body.to_string(),
    )
        .into_response()
}

fn fields(query: &str) -> HashMap<String, String> {
    let url = Url::parse(&format!("http://localhost/?{query}")).unwrap();
    url.query_pairs().into_owned().collect()
}

async fn about_resource(State(book): State<Shared>) -> Response {
    let book = book.lock().unwrap();
    let origin = &book.origin;
    let service = if book.hidden {
        format!("{origin}/hidden")
    } else {
        origin.clone()
    };
    answer(json!({
        "resource": format!("{origin}/mcp"), "authorization_servers": [service],
        "scopes_supported": ["tools"]
    }))
}

async fn about_sign_in(State(book): State<Shared>) -> Response {
    let book = book.lock().unwrap();
    let origin = &book.origin;
    let at = |own: &Option<String>, path| own.clone().unwrap_or(format!("{origin}/{path}"));
    let issuer = if book.hidden {
        format!("{origin}/hidden")
    } else {
        origin.clone()
    };
    answer(json!({
        "issuer": issuer,
        "authorization_endpoint": at(&book.authorize, "authorize"),
        "token_endpoint": at(&book.token, "token"),
        "registration_endpoint": at(&book.register, "register"),
        "response_types_supported": ["code"],
        "code_challenge_methods_supported": ["S256"]
    }))
}

async fn register(State(book): State<Shared>, body: String) -> Response {
    let mut book = book.lock().unwrap();
    if let Some(status) = book.refuses {
        return status.into_response();
    }
    let body: Value = serde_json::from_str(&body).unwrap();
    book.redirect = body["redirect_uris"][0].as_str().unwrap().into();
    assert!(book.redirect.starts_with("http://127.0.0.1:"));
    let mut client = json!({"client_id": "client", "redirect_uris": [book.redirect]});
    if book.confidential {
        client["client_secret"] = "secret-client".into();
    }
    answer(client)
}

async fn token(State(book): State<Shared>, headers: HeaderMap, body: String) -> Response {
    let mut book = book.lock().unwrap();
    let body = fields(&body);
    let no =
        |error: &str| (StatusCode::BAD_REQUEST, answer(json!({"error": error}))).into_response();
    if book.confidential {
        let given = headers.get(header::AUTHORIZATION);
        let given = given.and_then(|it| it.to_str().ok()?.strip_prefix("Basic "));
        let given = general_purpose::STANDARD.decode(given.unwrap_or_default());
        if given.unwrap() != b"client:secret-client" {
            return no("invalid_client");
        }
    }
    if body["resource"] != format!("{}/mcp", book.origin) {
        return no("invalid_target");
    }
    if body["grant_type"] == "refresh_token" {
        if book.renewal.as_ref() != Some(&body["refresh_token"]) {
            return no("invalid_grant");
        }
        book.renewed += 1;
        return book.tokens();
    }
    let verifier = Sha256::digest(body["code_verifier"].as_bytes());
    let verifier = general_purpose::URL_SAFE_NO_PAD.encode(verifier);
    if body["code"] != "secret-code"
        || body["redirect_uri"] != book.redirect
        || verifier != book.challenge
    {
        return no("invalid_grant");
    }
    book.tokens()
}

/// Only let requests with a token through that still works.
async fn guard(State(book): State<Shared>, request: Request, next: Next) -> Response {
    let (known, origin, hidden) = {
        let book = book.lock().unwrap();
        let given = request.headers().get(header::AUTHORIZATION);
        let known = book.access.as_ref().is_some_and(|(token, end)| {
            given.is_some_and(|given| *given == format!("Bearer {token}")) && Instant::now() < *end
        });
        (known || book.free, book.origin.clone(), book.hidden)
    };
    if known {
        return next.run(request).await;
    }
    let about = if hidden {
        if request.method() != "POST" {
            return StatusCode::METHOD_NOT_ALLOWED.into_response();
        }
        format!("{origin}/hidden/about")
    } else {
        format!("{origin}/.well-known/oauth-protected-resource/mcp")
    };
    let challenge = format!("Bearer resource_metadata=\"{about}\"");
    (
        StatusCode::UNAUTHORIZED,
        [(header::WWW_AUTHENTICATE, challenge)],
    )
        .into_response()
}

/// The whole site can be down, and what is hidden is not at the usual addresses.
async fn gate(State(book): State<Shared>, request: Request, next: Next) -> Response {
    let (down, hidden) = {
        let book = book.lock().unwrap();
        (book.down, book.hidden || book.free)
    };
    let path = request.uri().path();
    let usual = path.starts_with("/.well-known/") && !path.ends_with("/hidden");
    match down {
        Some(status) => status.into_response(),
        None if hidden && usual => StatusCode::NOT_FOUND.into_response(),
        None => next.run(request).await,
    }
}

/// Everything that the program writes to the log, as `logs.rs` of the window takes it.
struct Log;
static LINES: Mutex<Vec<String>> = Mutex::new(Vec::new());

impl log::Log for Log {
    fn enabled(&self, metadata: &log::Metadata) -> bool {
        let target = metadata.target();
        let ours = target.starts_with("nexus");
        !target.starts_with("rmcp") && (ours || metadata.level() <= log::Level::Warn)
    }
    fn log(&self, record: &log::Record) {
        if self.enabled(record.metadata()) {
            LINES.lock().unwrap().push(record.args().to_string());
        }
    }
    fn flush(&self) {}
}

/// The server, the program that uses it, and the folder of its settings.
struct World {
    book: Shared,
    server: ToolServer,
    servers: Servers,
    folder: PathBuf,
    _runtime: Runtime,
}

impl World {
    fn new(name: &str, lasts: u64, confidential: bool) -> Self {
        static ONCE: Once = Once::new();
        ONCE.call_once(|| {
            log::set_logger(&Log).unwrap();
            log::set_max_level(log::LevelFilter::Trace);
            nexus_language::Language::English.select();
        });
        let runtime = Runtime::new().unwrap();
        let listener = runtime.block_on(TcpListener::bind("127.0.0.1:0")).unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let book = Arc::new(Mutex::new(Book {
            origin: origin.clone(),
            lasts,
            confidential,
            ..Book::default()
        }));
        let service = StreamableHttpService::new(
            || Ok(Echo),
            Arc::new(LocalSessionManager::default()),
            Default::default(),
        );
        let service = Router::new()
            .fallback_service(service)
            .layer(from_fn_with_state(book.clone(), guard));
        let well_known = "/.well-known/oauth";
        let router = Router::new()
            .route(
                &format!("{well_known}-protected-resource/mcp"),
                get(about_resource),
            )
            .route(
                &format!("{well_known}-authorization-server"),
                get(about_sign_in),
            )
            .route("/register", post(register))
            .route("/token", post(token))
            .route("/hidden/about", get(about_resource))
            .route(
                &format!("{well_known}-authorization-server/hidden"),
                get(about_sign_in),
            )
            .nest("/mcp", service)
            .layer(from_fn_with_state(book.clone(), gate))
            .with_state(book.clone());
        runtime.spawn(async move { axum::serve(listener, router).await });
        let folder = env::temp_dir().join(format!("nexus-sign-in-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&folder);
        let server = ToolServer {
            url: format!("{origin}/mcp"),
            ..ToolServer::default()
        };
        let mut world = Self {
            book,
            server,
            servers: Servers::new(SignIns::in_file(&folder.join("config.json"))),
            folder,
            _runtime: runtime,
        };
        world.restart();
        world
    }

    /// As if the program had ended and begun again.
    fn restart(&mut self) {
        self.servers.end();
        self.servers = Servers::new(SignIns::in_file(&self.folder.join("config.json")));
        let server = self.server.clone();
        self.servers.set([("test".into(), server)].into());
    }

    fn status(&self) -> Status {
        self.servers.status()["test"].clone()
    }

    fn until(&self, what: &str, holds: impl Fn(Status) -> bool) {
        let begin = Instant::now();
        while !holds(self.status()) {
            let now = self.status();
            assert!(begin.elapsed() < Duration::from_secs(20), "{what}: {now:?}");
            thread::sleep(Duration::from_millis(20));
        }
    }

    /// Wait until the user has to sign in, with this text about the last try.
    fn asks(&self, why: &str) {
        self.until("asks for a sign-in", |status| {
            matches!(status, Status::SignedOut(text) if if why.is_empty() { text.is_empty() } else { text.contains(why) })
        });
    }

    fn ready(&self) {
        let ready = Status::Ready {
            tools: vec!["echo".into()],
            signed_in: true,
        };
        self.until("is ready", |status| status == ready);
    }

    /// Begin a sign-in. Returns what the page in the browser is asked for.
    fn open(&self) -> HashMap<String, String> {
        let (send, page): (_, Receiver<String>) = channel();
        self.servers.sign_in("test", move |url| {
            send.send(url.into()).unwrap();
            Ok(())
        });
        let page = page.recv_timeout(Duration::from_secs(20)).unwrap();
        assert_eq!(self.status(), Status::SigningIn);
        let mut book = self.book.lock().unwrap();
        let usual = format!("{}/authorize", book.origin);
        let authorize = book.authorize.as_ref().unwrap_or(&usual);
        assert!(page.starts_with(&format!("{authorize}?")));
        let page = fields(page.split_once('?').unwrap().1);
        assert_eq!(page["code_challenge_method"], "S256");
        assert_eq!(page["resource"], format!("{}/mcp", book.origin));
        assert_eq!(page["redirect_uri"], book.redirect);
        assert_eq!((&*page["client_id"], &*page["scope"]), ("client", "tools"));
        book.challenge.clone_from(&page["code_challenge"]);
        page
    }

    fn sign_in(&self) {
        self.asks("");
        let page = self.open();
        let answer = visit(&page, &format!("code=secret-code&state={}", page["state"]));
        assert!(
            answer.starts_with("HTTP/1.1 200") && answer.contains("signed in"),
            "{answer}"
        );
        self.ready();
        let log = LINES.lock().unwrap().join("\n");
        assert!(log.contains("test: signed in"));
        assert!(!log.contains(&page["state"]) && !log.contains(&page["code_challenge"]));
    }

    fn call(&self) -> Result<String, String> {
        let cancel = Cancel::default();
        let result = self.servers.call("task", "test__echo", &json!({}), &cancel);
        result.map(|it| it.text).map_err(|error| error.to_string())
    }

    /// The only file that can have a token.
    fn kept(&self) -> String {
        for file in fs::read_dir(&self.folder).into_iter().flatten() {
            assert_eq!(file.unwrap().file_name(), "mcp-sign-ins.json");
        }
        fs::read_to_string(self.folder.join("mcp-sign-ins.json")).unwrap_or_default()
    }
}

impl Drop for World {
    fn drop(&mut self) {
        self.servers.end();
        let _ = fs::remove_dir_all(&self.folder);
        if !thread::panicking() {
            let log = LINES.lock().unwrap().join("\n");
            assert!(!log.contains("secret") && !log.contains("http://"), "{log}");
        }
    }
}

/// The browser goes to the address that the page sends it back to.
fn visit(page: &HashMap<String, String>, query: &str) -> String {
    let url = Url::parse(&page["redirect_uri"]).unwrap();
    let mut stream = TcpStream::connect(("127.0.0.1", url.port().unwrap())).unwrap();
    let path = url.path();
    write!(
        stream,
        "GET {path}?{query} HTTP/1.1\r\nHost: localhost\r\n\r\n"
    )
    .unwrap();
    let mut answer = String::new();
    stream.read_to_string(&mut answer).unwrap();
    answer
}

#[test]
fn a_sign_in_lasts_until_the_user_signs_out() {
    let mut world = World::new("lasts", 3600, false);
    world.sign_in();
    assert_eq!(world.call().unwrap(), "echo");
    assert!(world.kept().contains("secret-access-1"));

    // Off and on, and a new start, need no browser.
    let mut off = world.server.clone();
    off.enabled = false;
    world.servers.set([("test".into(), off)].into());
    world.restart();
    world.ready();

    world.servers.sign_out("test");
    world.asks("");
    assert!(!world.kept().contains("secret"));
    assert!(world.servers.tools().is_empty());

    world.sign_in();
    world.servers.set(BTreeMap::new());
    let begin = Instant::now();
    while world.kept().contains("secret") {
        assert!(begin.elapsed() < Duration::from_secs(10));
        thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn another_address_gets_no_token() {
    let world = World::new("moved", 3600, false);
    world.sign_in();
    let mut moved = world.server.clone();
    moved.url += "?x=1";
    world.servers.set([("test".into(), moved)].into());
    world.asks("");
    assert!(!world.kept().contains("secret"));
}

#[test]
fn a_token_is_renewed_until_the_server_says_no() {
    for confidential in [false, true] {
        let mut world = World::new(&format!("renewed-{confidential}"), 2, confidential);
        world.sign_in();
        thread::sleep(Duration::from_secs(2));
        assert_eq!(world.call().unwrap(), "echo");
        assert!(world.book.lock().unwrap().renewed > 0);
        // The secret of the program is still there after a new start.
        world.restart();
        thread::sleep(Duration::from_secs(2));
        world.ready();
        assert_eq!(world.call().unwrap(), "echo");

        // Not with the server any more, so the next request ends the session.
        {
            let mut book = world.book.lock().unwrap();
            (book.access, book.renewal) = (None, None);
        }
        assert!(world.call().is_err());
        world.asks("");
        assert!(!world.kept().contains("secret"));
        world.sign_in();
    }
}

#[test]
fn only_the_browser_of_this_sign_in_ends_it() {
    let world = World::new("state", 3600, false);
    world.asks("");
    let page = world.open();
    for query in [
        "code=secret-code&state=wrong",
        "code=secret-code",
        "error=access_denied",
    ] {
        assert!(visit(&page, query).starts_with("HTTP/1.1 400"));
    }
    // Some connections of a browser never ask for anything.
    let port = Url::parse(&page["redirect_uri"]).unwrap().port().unwrap();
    let _idle = TcpStream::connect(("127.0.0.1", port)).unwrap();
    assert_eq!(world.status(), Status::SigningIn);
    assert_eq!(world.book.lock().unwrap().given, 0);
    visit(&page, &format!("code=secret-code&state={}", page["state"]));
    world.ready();
}

#[test]
fn the_user_can_say_no() {
    let world = World::new("no", 3600, false);
    world.asks("");
    let page = world.open();
    let answer = visit(
        &page,
        &format!("error=access_denied&state={}", page["state"]),
    );
    assert!(answer.contains("declined"));
    world.asks("declined");

    let page = world.open();
    world.servers.cancel_sign_in("test");
    world.asks("");
    let port = Url::parse(&page["redirect_uri"]).unwrap().port().unwrap();
    // Something else can have the port by now, but nobody there finishes this sign-in.
    if let Ok(mut other) = TcpStream::connect(("127.0.0.1", port)) {
        let query = format!("code=secret-code&state={}", page["state"]);
        let _ = write!(other, "GET /callback?{query} HTTP/1.1\r\n\r\n");
        thread::sleep(Duration::from_millis(500));
    }
    assert_eq!(world.status(), Status::SignedOut(String::new()));
    assert_eq!(world.book.lock().unwrap().given, 0);

    // A code that the server does not take.
    let page = world.open();
    visit(&page, &format!("code=secret-other&state={}", page["state"]));
    world.asks("Try again");
    world.servers.sign_in("test", |_| Err("no browser".into()));
    world.asks("Try again");
    assert!(world.book.lock().unwrap().given == 0 && world.kept().is_empty());
}

#[test]
fn a_wrong_key_is_not_a_sign_in() {
    let world = World::new("key", 3600, false);
    world.asks("");
    let mut server = world.server.clone();
    let key = "Bearer secret-wrong".into();
    server.headers.insert("authorization".into(), key);
    world.servers.set([("test".into(), server)].into());
    world.until(
        "fails",
        |status| matches!(status, Status::Failed(text) if text.contains("key")),
    );
}

#[test]
fn a_new_start_finds_what_only_the_refusal_told() {
    let mut world = World::new("hidden", 2, false);
    world.book.lock().unwrap().hidden = true;
    world.restart();
    world.sign_in();
    thread::sleep(Duration::from_secs(2));
    // This needs a renewal.
    world.restart();
    world.ready();
    assert_eq!(world.call().unwrap(), "echo");
}

#[test]
fn a_site_that_is_down_takes_no_sign_in_away() {
    let mut world = World::new("down", 3600, false);
    world.sign_in();
    for status in [
        StatusCode::FORBIDDEN,
        StatusCode::NOT_FOUND,
        StatusCode::BAD_GATEWAY,
    ] {
        world.book.lock().unwrap().down = Some(status);
        world.restart();
        world.until("cannot connect", |status| {
            !matches!(status, Status::Connecting)
        });
        assert!(world.kept().contains("secret-access-1"), "{status}");
        world.book.lock().unwrap().down = None;
        world.servers.retry("test");
        world.ready();
    }
}

#[test]
fn a_server_can_change_its_sign_in() {
    let mut world = World::new("change", 3600, false);
    world.sign_in();
    // Now only the refusal says where to read about it.
    world.book.lock().unwrap().hidden = true;
    world.restart();
    world.sign_in();
    {
        let mut book = world.book.lock().unwrap();
        (book.hidden, book.free) = (false, true);
    }
    world.restart();
    world.until(
        "is ready without a sign-in",
        |status| matches!(status, Status::Ready { signed_in, .. } if !signed_in),
    );
}

#[test]
fn a_renewal_goes_nowhere_unsafe() {
    let mut world = World::new("unsafe", 3600, false);
    world.sign_in();
    // The server here has no HTTPS itself, so this stands for what is not allowed.
    world.book.lock().unwrap().token = Some("ftp://127.0.0.1/token".into());
    world.restart();
    world.asks("");
    assert!(world.kept().contains("secret-access-1"));
}

#[test]
fn a_registration_that_can_work_later_is_no_refusal() {
    let world = World::new("register", 3600, false);
    let nobody = Some("http://127.0.0.1:9/register".to_string());
    for (refuses, register, text) in [
        (Some(StatusCode::SERVICE_UNAVAILABLE), None, "later"),
        (Some(StatusCode::TOO_MANY_REQUESTS), None, "later"),
        (None, nobody, "later"),
        (Some(StatusCode::FORBIDDEN), None, "may not support"),
    ] {
        world.until("asks", |status| matches!(status, Status::SignedOut(_)));
        {
            let mut book = world.book.lock().unwrap();
            (book.refuses, book.register) = (refuses, register);
        }
        world.servers.sign_in("test", |_| unreachable!());
        world.asks(text);
    }
}

#[test]
fn a_page_elsewhere_has_to_name_the_service() {
    let world = World::new("issuer", 3600, false);
    let origin = world.book.lock().unwrap().origin.clone();
    let elsewhere = origin.replace("127.0.0.1", "localhost");
    world.book.lock().unwrap().authorize = Some(format!("{elsewhere}/authorize"));
    world.asks("");
    let page = world.open();
    let back = format!("code=secret-code&state={}", page["state"]);
    visit(&page, &back);
    world.asks("doesn’t support");
    assert_eq!(world.book.lock().unwrap().given, 0);

    let page = world.open();
    let back = format!("code=secret-code&state={}&iss={origin}", page["state"]);
    visit(&page, &back);
    world.ready();
}
