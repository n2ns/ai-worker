//! Real servers: this test program itself as a child process, and one that listens on this computer.

use nexus_core::{Cancel, Toolbox};
use nexus_mcp::{Servers, Status};
use nexus_settings::{SignIns, ToolServer};
use rmcp::{
    ErrorData, RoleServer, ServerHandler, ServiceExt,
    model::{
        CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock,
        InitializeRequestParams, InitializeResult, ListToolsResult, PaginatedRequestParams,
        ServerCapabilities, ServerConfig, SubscriptionFilter, Tool,
    },
    service::RequestContext,
    transport::streamable_http_server::{
        StreamableHttpServerConfig, StreamableHttpService, session::local::LocalSessionManager,
    },
};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    env, fs,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst},
    },
    thread,
    time::{Duration, Instant},
};
use tokio::{net::TcpListener, runtime::Runtime, sync::Notify};

/// The server under test. Its tools do what their names say.
#[derive(Clone, Default)]
struct Tester {
    /// Its tools cannot be listed so many times.
    broken: Arc<AtomicUsize>,
    /// After its tools have changed, it does not tell them any more.
    stuck: bool,
    /// The stream with its news ends after a moment.
    short: bool,
    /// It only knows the version without a handshake.
    newer: bool,
    more: Arc<AtomicBool>,
    changed: Arc<Notify>,
}

impl ServerHandler for Tester {
    fn get_info(&self) -> ServerConfig {
        let tools = ServerCapabilities::builder().enable_tools();
        let config = ServerConfig::new(tools.enable_tool_list_changed().build());
        config.with_instructions(" call echo first\n")
    }

    async fn initialize(
        &self,
        request: InitializeRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<InitializeResult, ErrorData> {
        if self.newer {
            return Err(ErrorData::invalid_request("no such version", None));
        }
        context.peer.set_peer_info(request.clone());
        self.negotiate_initialize(&request)
    }

    fn accepted_subscription_filter(
        &self,
        wanted: &SubscriptionFilter,
    ) -> Option<SubscriptionFilter> {
        Some(wanted.supported_by(&self.get_info().capabilities))
    }

    async fn listen(&self, context: rmcp::service::SubscriptionContext) -> Result<(), ErrorData> {
        if self.short {
            tokio::time::sleep(Duration::from_millis(300)).await;
            return Ok(());
        }
        loop {
            self.changed.notified().await;
            let _ = context.sink().notify_tool_list_changed().await;
        }
    }

    async fn list_tools(
        &self,
        _: Option<PaginatedRequestParams>,
        _: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        let mut names = vec!["echo", "fail", "wait", "variable", "child", "grow", "quit"];
        if self.stuck && self.more.load(SeqCst) {
            std::future::pending::<()>().await;
        }
        if self.more.load(SeqCst) {
            if self.broken.load(SeqCst) > 0 {
                self.broken.fetch_sub(1, SeqCst);
                return Err(ErrorData::internal_error("not now", None));
            }
            names.push("new");
        }
        let schema = json!({"type": "object"}).as_object().unwrap().clone();
        let tool = |name| Tool::new(name, format!("does {name}"), schema.clone());
        Ok(ListToolsResult::with_all_items(
            names.into_iter().map(tool).collect(),
        ))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        let given = Value::Object(request.arguments.unwrap_or_default());
        let text = given["text"].as_str().unwrap_or_default().to_string();
        let answer = match &*request.name {
            "echo" if text == "session" => {
                let meta = serde_json::to_value(&context.meta).unwrap();
                meta["sessionId"].as_str().unwrap_or_default().into()
            }
            "echo" => text,
            "fail" => return Ok(CallToolResult::error(vec![ContentBlock::text(text)]).into()),
            // The file tells that the server knows of the cancellation.
            "wait" => {
                fs::write(format!("{text}.begun"), "").unwrap();
                context.ct.cancelled().await;
                fs::write(text, "").unwrap();
                String::new()
            }
            "variable" => env::var(text).unwrap_or_default(),
            "child" => {
                let mut child = this_program("sleep");
                let child = child.stdout(Stdio::null()).stdin(Stdio::null()).spawn();
                format!("{} {}", std::process::id(), child.unwrap().id())
            }
            "grow" => {
                self.more.store(true, SeqCst);
                self.changed.notify_one();
                let _ = context.peer.notify_tool_list_changed().await;
                String::new()
            }
            "quit" => std::process::exit(3),
            _ => return Err(ErrorData::invalid_params("no such tool", None)),
        };
        Ok(CallToolResult::success(vec![ContentBlock::text(answer)]).into())
    }
}

const ROLE: &str = "NEXUS_TEST_ROLE";

fn this_program(role: &str) -> Command {
    let mut command = Command::new(env::current_exe().unwrap());
    command
        .args(["--exact", "as_a_server", "--nocapture"])
        .env(ROLE, role);
    command
}

/// Not a test, but what the child processes run. The lines of the test program before it are like the
/// noise that some real servers make.
#[test]
fn as_a_server() {
    match env::var(ROLE).as_deref() {
        Ok("sleep") => thread::sleep(Duration::from_secs(120)),
        Ok("quit") => std::process::exit(7),
        Ok(role) => {
            let tester = Tester {
                newer: matches!(role, "newer" | "short"),
                short: role == "short",
                stuck: role == "stuck",
                broken: Arc::new((if role == "broken" { 1 } else { 0 }).into()),
                ..Tester::default()
            };
            Runtime::new().unwrap().block_on(async {
                let service = tester.serve(rmcp::transport::stdio()).await;
                let _ = service.unwrap().waiting().await;
            });
            std::process::exit(0);
        }
        Err(_) => {}
    }
}

fn program(role: &str) -> ToolServer {
    let command = this_program(role);
    ToolServer {
        command: env::current_exe().unwrap().to_str().unwrap().into(),
        args: command
            .get_args()
            .map(|arg| arg.to_str().unwrap().into())
            .collect(),
        env: [(ROLE, role), ("SECRET", "made up")]
            .map(|(name, value)| (name.into(), value.into()))
            .into(),
        ..ToolServer::default()
    }
}

/// Nobody signs in here, so there is never a file.
fn no_servers() -> Servers {
    Servers::new(SignIns::in_file(Path::new("nowhere/config.json")))
}

fn connect(server: ToolServer) -> Servers {
    let servers = no_servers();
    servers.set([("test".into(), server)].into());
    servers
}

/// Wait until it holds.
fn until(what: &str, mut holds: impl FnMut() -> bool) {
    let begin = Instant::now();
    while !holds() {
        assert!(begin.elapsed() < Duration::from_secs(20), "{what}");
        thread::sleep(Duration::from_millis(20));
    }
}

fn status(servers: &Servers) -> Status {
    servers.status()["test"].clone()
}

fn ready(servers: &Servers) -> bool {
    matches!(status(servers), Status::Ready { .. })
}

fn failed(servers: &Servers) -> bool {
    matches!(status(servers), Status::Failed(_))
}

fn call(servers: &Servers, tool: &str, text: &str) -> Result<String, String> {
    let name = format!("test__{tool}");
    let result = servers.call("task 1", &name, &json!({"text": text}), &Cancel::default());
    let result = result.map(|output| output.text);
    result.map_err(|error| error.to_string())
}

/// What works the same over every kind of connection.
fn try_all(servers: &Servers, name: &str) {
    until("connects", || ready(servers));
    let tools = servers.tools();
    assert_eq!(tools[0].name, "test__echo");
    assert_eq!(tools[0].description, "does echo");
    assert_eq!(servers.guides(), ["服务“test”：\ncall echo first"]);
    assert_eq!(
        tools[0].parameters,
        json!({"type": "object", "properties": {}})
    );

    assert_eq!(call(servers, "echo", "你好").unwrap(), "你好");
    // It gets to know which task calls it.
    assert_eq!(call(servers, "echo", "session").unwrap(), "task 1");
    assert_eq!(call(servers, "fail", "too hot").unwrap_err(), "too hot");
    assert!(call(servers, "missing", "").is_err());
    let error = servers.call("task 1", "test__echo", &json!([]), &Cancel::default());
    assert!(error.is_err());

    let file = Files::new(name);
    let cancel = Cancel::default();
    thread::scope(|scope| {
        let call = scope.spawn(|| {
            let arguments = json!({"text": file.0});
            servers.call("task 1", "test__wait", &arguments, &cancel)
        });
        until("begins", || file.begun().exists());
        assert!(!file.0.exists());
        cancel.cancel();
        let begin = Instant::now();
        assert!(call.join().unwrap().is_err());
        assert!(begin.elapsed() < Duration::from_millis(500));
    });
    until("the server hears of the cancellation", || file.0.exists());

    // Cancelled before it begins, so nothing happens there.
    assert!(
        servers
            .call("task 1", "test__grow", &json!({}), &cancel)
            .is_err()
    );
    assert_eq!(call(servers, "echo", "still 7").unwrap(), "still 7");
    assert_eq!(servers.tools().len(), 7);
    call(servers, "grow", "").unwrap();
    until("the new tool", || {
        servers.tools().iter().any(|tool| tool.name == "test__new")
    });
}

struct Files(PathBuf);

impl Files {
    fn new(name: &str) -> Self {
        let files = Self(env::temp_dir().join(format!("nexus-mcp-{name}-{}", std::process::id())));
        files.remove();
        files
    }
    fn begun(&self) -> PathBuf {
        format!("{}.begun", self.0.display()).into()
    }
    fn remove(&self) {
        let _ = fs::remove_file(&self.0);
        let _ = fs::remove_file(self.begun());
    }
}

impl Drop for Files {
    fn drop(&mut self) {
        self.remove();
    }
}

#[test]
fn a_program_connects_and_comes_back() {
    let servers = connect(program("stdio"));
    assert_eq!(status(&servers), Status::Connecting);
    try_all(&servers, "stdio");
    assert_eq!(call(&servers, "variable", "SECRET").unwrap(), "made up");

    let before = call(&servers, "child", "").unwrap();
    let begin = Instant::now();
    assert!(call(&servers, "quit", "").is_err());
    // Its child may keep the pipes open, which happens on Windows.
    assert!(begin.elapsed() < Duration::from_secs(10));
    until("the loss is known", || !ready(&servers));
    until("it is connected again", || ready(&servers));
    assert!(begin.elapsed() > Duration::from_secs(1));
    assert_ne!(call(&servers, "child", "").unwrap(), before);
    until("what it started is gone", || !any_runs(&before));

    servers.retry("test");
    let before = call(&servers, "child", "");
    servers.retry("test");
    until("it is another one", || {
        call(&servers, "child", "").is_ok_and(|now| Ok(now) != before)
    });
}

#[cfg(unix)]
#[test]
fn a_path_of_its_own_still_leads_to_the_usual_places() {
    let mut server = program("stdio");
    server.env.insert("PATH".into(), "/its/own".into());
    let servers = connect(server);
    until("connects", || ready(&servers));
    let path = call(&servers, "variable", "PATH").unwrap();
    let mut places = path.split(':');
    assert_eq!(places.next(), Some("/its/own"), "{path}");
    // Not every computer has all of them.
    let places: Vec<_> = places.collect();
    for usual in ["/opt/homebrew/bin", "/usr/local/bin"] {
        let there = std::path::Path::new(usual).is_dir();
        assert_eq!(places.contains(&usual), there, "{usual} in {path}");
    }
}

#[test]
fn a_server_with_only_the_newer_version_works() {
    try_all(&connect(program("newer")), "newer");
}

#[test]
fn a_server_elsewhere_connects_and_comes_back() {
    let server = Elsewhere::start("127.0.0.1:0");
    let address = server.address.clone();
    let servers = connect(ToolServer {
        url: format!("http://{address}/mcp"),
        ..ToolServer::default()
    });
    try_all(&servers, "http");

    drop(server);
    assert!(call(&servers, "echo", "a").is_err());
    until("the loss is known", || failed(&servers));
    let _server = Elsewhere::start(&address);
    until("it is connected again", || ready(&servers));
    assert_eq!(call(&servers, "echo", "b").unwrap(), "b");
}

#[test]
fn a_server_that_was_replaced_shows_its_new_tools() {
    let server = Elsewhere::start("127.0.0.1:0");
    let address = server.address.clone();
    let servers = connect(ToolServer {
        url: format!("http://{address}/mcp"),
        ..ToolServer::default()
    });
    until("connects", || ready(&servers));
    drop(server);
    let _server = Elsewhere::with(&address, true);
    until("the new tool", || {
        let _ = call(&servers, "echo", "a");
        servers.tools().iter().any(|tool| tool.name == "test__new")
    });
}

#[test]
fn a_call_goes_on_while_the_news_begin_again() {
    let servers = connect(program("short"));
    until("connects", || ready(&servers));
    let file = Files::new("news");
    let cancel = Cancel::default();
    thread::scope(|scope| {
        let call =
            scope.spawn(|| servers.call("task 1", "test__wait", &json!({"text": file.0}), &cancel));
        thread::sleep(Duration::from_secs(1));
        assert!(!call.is_finished() && ready(&servers));
        cancel.cancel();
    });
    until("the server knows it", || fs::exists(&file.0).unwrap());
}

#[test]
fn asks_again_for_new_tools_after_an_error() {
    let servers = connect(program("broken"));
    until("connects", || ready(&servers));
    call(&servers, "grow", "").unwrap();
    until("the new tool", || {
        servers.tools().iter().any(|tool| tool.name == "test__new")
    });
}

/// `list_tools` hangs in all of these.
#[test]
fn a_stuck_server_ends_soon() {
    let begin = || {
        let servers = connect(program("stuck"));
        until("connects", || ready(&servers));
        let ids = call(&servers, "child", "").unwrap();
        call(&servers, "grow", "").unwrap();
        thread::sleep(Duration::from_millis(200));
        (servers, ids, Instant::now())
    };
    let (servers, ids, since) = begin();
    servers.set(BTreeMap::new());
    until("removed", || !any_runs(&ids));
    assert!(since.elapsed() < Duration::from_secs(5));

    let (servers, ids, since) = begin();
    servers.set([("test".into(), program("stdio"))].into());
    servers.end();
    assert!(!any_runs(&ids) && since.elapsed() < Duration::from_secs(5));
}

/// It stops at once when it is dropped, with all connections.
struct Elsewhere {
    address: String,
    _runtime: Runtime,
}

impl Elsewhere {
    fn start(address: &str) -> Self {
        Self::with(address, false)
    }

    fn with(address: &str, more: bool) -> Self {
        let runtime = Runtime::new().unwrap();
        // The system can take a moment to give back the port of the one before.
        let mut listener = None;
        until("the port is free", || {
            listener = runtime.block_on(TcpListener::bind(address)).ok();
            listener.is_some()
        });
        let listener = listener.unwrap();
        let address = listener.local_addr().unwrap().to_string();
        let tester = Tester::default();
        tester.more.store(more, SeqCst);
        let service = StreamableHttpService::new(
            move || Ok(tester.clone()),
            Arc::new(LocalSessionManager::default()),
            StreamableHttpServerConfig::default(),
        );
        let locked = axum::Router::new()
            .fallback_service(service.clone())
            .layer(axum::middleware::from_fn(lock));
        let router = axum::Router::new()
            .nest_service("/mcp", service)
            .nest("/locked", locked);
        runtime.spawn(async move { axum::serve(listener, router).await });
        Self {
            address,
            _runtime: runtime,
        }
    }
}

/// Only let requests through that have the key in a header or in the address.
async fn lock(
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Result<axum::response::Response, axum::http::StatusCode> {
    let header = request.headers().get("authorization");
    let header = header.is_some_and(|header| header == "Bearer made-up");
    if header || request.uri().query() == Some("key=made-up") {
        Ok(next.run(request).await)
    } else {
        Err(axum::http::StatusCode::UNAUTHORIZED)
    }
}

#[test]
fn sends_the_key_in_a_header_or_in_the_address() {
    let server = Elsewhere::start("127.0.0.1:0");
    let url = format!("http://{}/locked", server.address);
    let mut header = ToolServer {
        url: url.clone(),
        ..ToolServer::default()
    };
    let bearer = "Bearer made-up".into();
    header.headers.insert("Authorization".into(), bearer);
    let query = ToolServer {
        url: format!("{url}?key=made-up"),
        ..ToolServer::default()
    };
    for server in [header, query] {
        let servers = connect(server);
        until("connects", || ready(&servers));
        assert_eq!(call(&servers, "echo", "a").unwrap(), "a");
    }
}

#[test]
fn tells_why_a_server_cannot_be_used() {
    let servers = no_servers();
    let address = |url: &str| ToolServer {
        url: url.into(),
        ..ToolServer::default()
    };
    let missing = ToolServer {
        command: "nexus-no-such-program".into(),
        ..ToolServer::default()
    };
    let off = ToolServer {
        enabled: false,
        ..missing.clone()
    };
    let secret = Elsewhere::start("127.0.0.1:0");
    let wrong = format!("http://{}/other?key=made-up", secret.address);
    let locked = address(&format!("http://{}/locked?key=made-up-too", secret.address));
    let mut header = address("http://127.0.0.1:9/");
    header.headers.insert("bad name".into(), "value".into());
    let all = [
        ("empty", ToolServer::default(), "neither"),
        ("missing", missing, "nexus-no-such-program"),
        ("quits", program("quit"), "code 7"),
        ("scheme", address("ftp://example.com"), "http://"),
        (
            "nobody",
            address("http://127.0.0.1:9/?key=made-up"),
            "cannot be reached",
        ),
        ("wrong", address(&wrong), "no tools at this address"),
        ("locked", locked, "check the key"),
        ("header", header, "bad name"),
        ("off", off, ""),
    ];
    nexus_language::Language::English.select();
    servers.set(
        all.iter()
            .map(|(name, server, _)| ((*name).into(), server.clone()))
            .collect(),
    );
    for (name, _, expected) in all {
        if expected.is_empty() {
            assert_eq!(servers.status()[name], Status::Off);
            continue;
        }
        until(name, || matches!(servers.status()[name], Status::Failed(_)));
        let Status::Failed(text) = &servers.status()[name] else {
            unreachable!();
        };
        assert!(
            text.contains(expected) && !text.contains("made-up"),
            "{name}: {text}"
        );
    }
    assert!(servers.tools().is_empty());
}

#[test]
fn only_a_changed_server_starts_again_and_nothing_stays_behind() {
    let servers = connect(program("stdio"));
    until("connects", || ready(&servers));
    let first = call(&servers, "child", "").unwrap();
    assert!(all_run(&first));

    // Another one does not touch it.
    let two: BTreeMap<_, _> = [
        ("test".to_string(), program("stdio")),
        ("other".to_string(), program("newer")),
    ]
    .into();
    servers.set(two.clone());
    until("the other", || {
        servers
            .tools()
            .iter()
            .any(|tool| tool.name == "other__echo")
    });
    assert!(all_run(&first) && ready(&servers));

    let mut changed = two;
    changed
        .get_mut("test")
        .unwrap()
        .env
        .insert("MORE".into(), "x".into());
    changed.remove("other");
    servers.set(changed.clone());
    assert_eq!(servers.status().len(), 1);
    until("the old one has ended", || !any_runs(&first));
    until("the new one", || ready(&servers));
    let second = call(&servers, "child", "").unwrap();

    changed.get_mut("test").unwrap().enabled = false;
    servers.set(changed.clone());
    assert_eq!(status(&servers), Status::Off);
    until("it has ended", || !any_runs(&second));

    changed.get_mut("test").unwrap().enabled = true;
    servers.set(changed);
    until("on again", || ready(&servers));
    let third = call(&servers, "child", "").unwrap();
    let begin = Instant::now();
    let other = servers.clone();
    other.end();
    assert!(begin.elapsed() < Duration::from_secs(3));
    assert!(!any_runs(&third));
    other.end();
    servers.set([("test".into(), program("stdio"))].into());
    assert!(servers.status().is_empty());
}

/// The servers of the user are often scripts that start another program.
#[test]
fn a_script_starts_without_its_ending_and_ends_with_its_program() {
    let directory = Files::new("script").0.clone();
    fs::create_dir_all(&directory).unwrap();
    let me = env::current_exe().unwrap();
    if cfg!(windows) {
        let text = format!("@echo off\r\n\"{}\" %*\r\n", me.display());
        fs::write(directory.join("tool.cmd"), text).unwrap();
        // npm also puts one for other systems there.
        fs::write(directory.join("tool"), "#!/bin/sh\n").unwrap();
    } else {
        write_script(
            &directory.join("tool"),
            &format!("#!/bin/sh\n'{}' \"$@\"\n", me.display()),
        );
    }
    let mut server = program("stdio");
    server.command = "tool".into();
    server.env.insert("PATH".into(), {
        let path = env::var_os("PATH").unwrap_or_default();
        let all = [directory.clone()]
            .into_iter()
            .chain(env::split_paths(&path));
        env::join_paths(all).unwrap().into_string().unwrap()
    });
    server.args.push("a b&c".into());
    let servers = connect(server);
    until("connects", || ready(&servers));
    let ids = call(&servers, "child", "").unwrap();
    assert!(all_run(&ids));
    drop(servers);
    until("all have ended", || !any_runs(&ids));
    fs::remove_dir_all(directory).unwrap();
}

#[cfg(unix)]
fn write_script(path: &Path, text: &str) {
    use std::os::unix::fs::PermissionsExt;
    fs::write(path, text).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

#[cfg(windows)]
fn write_script(_: &Path, _: &str) {}

fn all_run(ids: &str) -> bool {
    ids.split(' ').all(runs)
}

fn any_runs(ids: &str) -> bool {
    ids.split(' ').any(runs)
}

#[cfg(unix)]
fn runs(id: &str) -> bool {
    // A process that nobody has waited for yet has ended all the same.
    let state = Command::new("ps")
        .args(["-o", "stat=", "-p", id])
        .output()
        .unwrap();
    let state = String::from_utf8(state.stdout).unwrap();
    !state.trim().is_empty() && !state.starts_with('Z')
}

#[cfg(windows)]
fn runs(id: &str) -> bool {
    let filter = format!("PID eq {id}");
    let list = Command::new("tasklist")
        .args(["/nh", "/fo", "csv", "/fi", &filter])
        .output();
    String::from_utf8_lossy(&list.unwrap().stdout).contains(&format!("\"{id}\""))
}
