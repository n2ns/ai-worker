//! The connection to one server, which is made again whenever it is lost.

use crate::{
    Status, lock, names,
    problem::{Problem, Refusal},
    process::Process,
    sign_in::{Account, Browser, Trouble},
    text,
};
use nexus_core::{Tool, pace};
use nexus_language::tr;
use nexus_settings::{SignIns, ToolServer};
use reqwest::header::{AUTHORIZATION, HeaderName, HeaderValue};
use rmcp::{
    ClientHandler, RoleClient,
    model::{
        ClientCapabilities, ClientConfig, ClientRequest, Implementation, PingRequest,
        ProtocolVersion, SubscriptionFilter,
    },
    service::{
        ClientInitializeError, ClientLifecycleMode, ClientServiceExt, NotificationContext, Peer,
        RunningService, ServiceError,
    },
    transport::{
        StreamableHttpClientTransport, streamable_http_client::StreamableHttpClientTransportConfig,
    },
};
use serde_json::{Map, Value, json};
use std::{
    collections::HashMap,
    convert::Infallible,
    pin::pin,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst},
    },
    time::{Duration, Instant},
};
use tokio::{
    runtime::Handle,
    select,
    sync::Notify,
    task::JoinHandle,
    time::{MissedTickBehavior, interval_at, sleep, timeout},
};
use tokio_util::{sync::CancellationToken, task::AbortOnDropHandle};

/// The first start can take long, because npx and others then download the program.
const START: Duration = Duration::from_secs(3 * 60);
const ANSWER: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 20 });
const SLOW: Duration = Duration::from_secs(10);
/// How often to ask a server elsewhere whether it is still there.
const CHECK: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 60 });
/// The pause before the next attempt, which doubles each time.
const FIRST_PAUSE: Duration = Duration::from_secs(2);
const LONGEST_PAUSE: Duration = Duration::from_secs(5 * 60);
/// How long a server may take to answer after the program that was started has ended.
const LEFT: Duration = Duration::from_secs(2);
/// How long the server may take for its last messages.
const GOODBYE: Duration = Duration::from_secs(1);

pub struct Link {
    pub server: ToolServer,
    shared: Arc<Shared>,
    stop: CancellationToken,
    /// Also for a server that is off, if the program of the time before is still ending.
    task: Option<JoinHandle<()>>,
    /// Only for a server elsewhere.
    account: Option<Account>,
}

/// What the task of the connection and the others know.
pub struct Shared {
    name: String,
    state: Mutex<State>,
    again: Notify,
    check: Notify,
    /// The calls that wait for their results.
    calls: AtomicUsize,
    /// The connection uses the sign-in of the user.
    signed_in: AtomicBool,
    /// The user wants to sign out.
    leave: AtomicBool,
    /// The user wants to sign in, until it begins.
    browser: Mutex<Option<(Browser, CancellationToken)>>,
    /// What came of the last sign-in, for the user.
    trouble: Mutex<String>,
}

/// One of the calls of [`Shared::calls`], until it is dropped.
pub struct Running(Arc<Shared>);

impl Drop for Running {
    fn drop(&mut self) {
        self.0.calls.fetch_sub(1, SeqCst);
    }
}

enum State {
    Off,
    Connecting,
    Ready {
        peer: Peer<RoleClient>,
        /// Each with its own name.
        tools: Vec<(String, Tool)>,
        /// How the server wants its tools to be used.
        guide: Option<String>,
    },
    Failed(Problem),
    /// The browser is open. This cancels it.
    SigningIn(CancellationToken),
}

/// A tool that can be used now.
pub struct Found {
    pub server: String,
    pub tool: String,
    pub peer: Peer<RoleClient>,
    pub shared: Arc<Shared>,
}

impl Link {
    /// Begin after the task `before`.
    pub fn new(
        name: &str,
        server: ToolServer,
        before: Option<JoinHandle<()>>,
        sign_ins: &SignIns,
        runtime: impl FnOnce() -> Handle,
    ) -> Self {
        let elsewhere = server.command.trim().is_empty() && !server.url.trim().is_empty();
        let account = elsewhere.then(|| Account::new(sign_ins.clone(), name, &server));
        let state = if server.enabled {
            State::Connecting
        } else {
            State::Off
        };
        let shared = Arc::new(Shared {
            name: name.into(),
            state: Mutex::new(state),
            again: Notify::new(),
            check: Notify::new(),
            calls: AtomicUsize::new(0),
            signed_in: AtomicBool::new(false),
            leave: AtomicBool::new(false),
            browser: Mutex::default(),
            trouble: Mutex::default(),
        });
        let stop = CancellationToken::new();
        let task = if server.enabled {
            let task = run(
                server.clone(),
                account.clone(),
                shared.clone(),
                stop.clone(),
                before,
            );
            Some(runtime().spawn(task))
        } else {
            before
        };
        Self {
            server,
            shared,
            stop,
            task,
            account,
        }
    }

    /// Returns the task, which ends when the program has ended.
    pub fn stop(self) -> Option<JoinHandle<()>> {
        self.stop.cancel();
        self.task
    }

    /// The server is not there any more, or has moved, so the sign-in goes with it.
    pub fn remove(self, runtime: impl FnOnce() -> Handle) -> Option<JoinHandle<()>> {
        let account = self.account.clone();
        let (name, task) = (self.shared.name.clone(), self.stop());
        let Some(account) = account else {
            return task;
        };
        Some(runtime().spawn(async move {
            // Until then it could still save a new token.
            if let Some(task) = task.map(AbortOnDropHandle::new) {
                let _ = task.await;
            }
            forget(&name, &account);
        }))
    }

    /// Let the user sign in, if that is what is missing.
    pub fn sign_in(&self, browser: Browser) {
        let mut state = lock(&self.shared.state);
        if let State::Failed(Problem::SignIn(_) | Problem::NotRenewed) = *state {
            let cancel = CancellationToken::new();
            *lock(&self.shared.browser) = Some((browser, cancel.clone()));
            *state = State::SigningIn(cancel);
            self.shared.again.notify_one();
        }
    }

    pub fn cancel_sign_in(&self) {
        if let State::SigningIn(cancel) = &*lock(&self.shared.state) {
            cancel.cancel();
        }
    }

    pub fn sign_out(&self) {
        if self.shared.signed_in.load(SeqCst) {
            self.shared.leave.store(true, SeqCst);
            self.shared.again.notify_one();
        }
    }

    pub fn retry(&self) {
        // One that is connecting would keep this for later.
        if !matches!(*lock(&self.shared.state), State::Connecting) {
            self.shared.again.notify_one();
        }
    }

    pub fn status(&self) -> Status {
        match &*lock(&self.shared.state) {
            State::Off => Status::Off,
            State::Connecting => Status::Connecting,
            State::Ready { tools, .. } => Status::Ready {
                tools: tools.iter().map(|(own, _)| own.clone()).collect(),
                signed_in: self.shared.signed_in.load(SeqCst),
            },
            State::Failed(problem @ (Problem::SignIn(_) | Problem::NotRenewed)) => {
                let mut why = lock(&self.shared.trouble).clone();
                if why.is_empty() && *problem == Problem::NotRenewed {
                    why = problem.text();
                }
                Status::SignedOut(why)
            }
            State::Failed(problem) => Status::Failed(problem.text()),
            State::SigningIn(_) => Status::SigningIn,
        }
    }

    /// For the log.
    pub fn state(&self) -> String {
        let state = match &*lock(&self.shared.state) {
            State::Off => "off".into(),
            State::Connecting => "connecting".into(),
            State::Ready { tools, .. } => format!("{} tools", tools.len()),
            State::Failed(problem) => problem.to_string(),
            State::SigningIn(_) => "signing in".into(),
        };
        format!("{}: {state}", self.shared.name)
    }

    pub fn tools(&self) -> Vec<Tool> {
        match &*lock(&self.shared.state) {
            State::Ready { tools, .. } => tools.iter().map(|(_, tool)| tool.clone()).collect(),
            _ => Vec::new(),
        }
    }

    /// What the server says about the use of its tools, for the model.
    pub fn guide(&self) -> Option<String> {
        match &*lock(&self.shared.state) {
            State::Ready { tools, guide, .. } if !tools.is_empty() => guide.clone(),
            _ => None,
        }
    }

    /// The tool with this name for the model.
    pub fn find(&self, name: &str) -> Option<Found> {
        let state = lock(&self.shared.state);
        let State::Ready { peer, tools, .. } = &*state else {
            return None;
        };
        let (own, _) = tools.iter().find(|(_, tool)| tool.name == name)?;
        Some(Found {
            server: self.shared.name.clone(),
            tool: own.clone(),
            peer: peer.clone(),
            shared: self.shared.clone(),
        })
    }
}

impl Shared {
    /// Look at once whether the server is still there.
    pub fn check(&self) {
        self.check.notify_one();
    }

    /// A call begins.
    pub fn begin(self: &Arc<Self>) -> Running {
        self.calls.fetch_add(1, SeqCst);
        Running(self.clone())
    }

    fn set(&self, state: State) {
        *lock(&self.state) = state;
    }

    fn offer(&self, peer: &Peer<RoleClient>, tools: Vec<rmcp::model::Tool>) {
        let tools = tools.into_iter().map(|tool| {
            let own = String::from(tool.name.clone());
            (own, describe(&self.name, tool))
        });
        let info = peer.peer_info();
        let guide = info.and_then(|info| info.instructions.clone());
        let guide = guide.filter(|text| !text.trim().is_empty());
        self.set(State::Ready {
            peer: peer.clone(),
            tools: tools.collect(),
            guide: guide.map(|text| text::guide(&self.name, &text)),
        });
    }
}

fn describe(server: &str, tool: rmcp::model::Tool) -> Tool {
    let mut parameters = Map::clone(&tool.input_schema);
    // Some services refuse a tool without these.
    parameters.entry("type").or_insert_with(|| json!("object"));
    parameters.entry("properties").or_insert_with(|| json!({}));
    Tool {
        name: names::name(server, &tool.name),
        description: match (tool.description, tool.title) {
            (Some(description), _) => description.into(),
            (None, title) => title.unwrap_or_default(),
        },
        parameters: Value::Object(parameters),
    }
}

fn forget(name: &str, account: &Account) {
    if let Err(error) = account.forget() {
        log::warn!("{name}: cannot delete the sign-in: {error}");
    }
}

/// Keep the server connected until `stop`.
async fn run(
    server: ToolServer,
    account: Option<Account>,
    shared: Arc<Shared>,
    stop: CancellationToken,
    before: Option<JoinHandle<()>>,
) {
    // If this task is aborted, the one before must end, too.
    if let Some(before) = before.map(AbortOnDropHandle::new) {
        let _ = before.await;
    }
    let name = &shared.name;
    let (mut pause, mut last) = (FIRST_PAUSE, None);
    let kind = if server.command.trim().is_empty() {
        "an address"
    } else {
        "a program"
    };
    let mut attempts = 0;
    loop {
        if shared.leave.swap(false, SeqCst)
            && let Some(account) = &account
        {
            forget(name, account);
            log::info!("{name}: signed out");
        }
        attempts += 1;
        let begin = Instant::now();
        let result = select! {
            // Otherwise it could still start the program.
            biased;
            _ = stop.cancelled() => return,
            result = connect(&server, account.as_ref()) => result,
        };
        let problem = match result {
            Ok((connection, tools)) => {
                let (took, count) = (begin.elapsed(), tools.len());
                let ms = took.as_millis();
                log::log!(
                    pace(took, SLOW),
                    "{name}: connected in {ms} ms at attempt {attempts}, {count} tools"
                );
                attempts = 0;
                shared.signed_in.store(connection.signed_in, SeqCst);
                lock(&shared.trouble).clear();
                shared.offer(connection.service.peer(), tools);
                let since = Instant::now();
                let end = connection.hold(&shared, &stop).await;
                // One that is lost again and again should not be asked all the time.
                if since.elapsed() > CHECK {
                    (pause, last) = (FIRST_PAUSE, None);
                }
                match end {
                    End::Stopped => {
                        log::debug!("{name}: disconnected");
                        return;
                    }
                    End::Again => {
                        shared.set(State::Connecting);
                        continue;
                    }
                    End::Lost(sign) => Problem::Lost(sign),
                }
            }
            Err(problem) => problem,
        };
        // The same problem again is no news.
        let level = if last.as_ref() == Some(&problem) {
            log::Level::Debug
        } else {
            log::Level::Warn
        };
        log::log!(
            level,
            "{name}, {kind}: {problem} after {:.1} s, failed attempts: {attempts}, try again in {} s",
            begin.elapsed().as_secs_f32(),
            pause.as_secs()
        );
        shared.set(State::Failed(problem.clone()));
        last = Some(problem.clone());
        loop {
            select! {
                _ = stop.cancelled() => return,
                _ = shared.again.notified() => {}
                _ = sleep(pause) => {
                    pause = (pause * 2).min(LONGEST_PAUSE);
                    break;
                }
            }
            let browser = lock(&shared.browser).take();
            if let (Some((browser, cancel)), Some(account)) = (browser, &account) {
                shared.set(State::SigningIn(cancel.clone()));
                let challenge = match &problem {
                    Problem::SignIn(challenge) => challenge.as_deref(),
                    _ => None,
                };
                let result = select! {
                    biased;
                    _ = stop.cancelled() => return,
                    _ = cancel.cancelled() => Err(Trouble::Cancelled),
                    result = account.sign_in(challenge, browser) => result,
                };
                if let Err(trouble) = result {
                    log::warn!("{name}: no sign-in: {trouble}");
                    *lock(&shared.trouble) = trouble.text();
                    shared.set(State::Failed(problem.clone()));
                    continue;
                }
                log::info!("{name}: signed in");
                // Only shown if it does not connect now.
                *lock(&shared.trouble) = tr!(
                    "登录完成了，但对方还是不让用。可以换个账号重新登录。",
                    "You signed in, but the server still doesn’t allow it. You can sign in with another account."
                );
            }
            shared.set(State::Connecting);
            (pause, last) = (FIRST_PAUSE, None);
            break;
        }
    }
}

struct Connection {
    service: RunningService<RoleClient, Client>,
    /// The server is a program that belongs to this connection.
    process: Option<Process>,
    /// The server says that it has other tools now.
    changed: Arc<Notify>,
    /// It has a newer version and only says so to those who listen.
    listen: bool,
    signed_in: bool,
}

enum End {
    Stopped,
    Again,
    /// With the sign of it.
    Lost(String),
}

/// How this program looks to the servers.
struct Client {
    changed: Arc<Notify>,
}

impl ClientHandler for Client {
    fn get_info(&self) -> ClientConfig {
        let me = Implementation::new("nexus", env!("CARGO_PKG_VERSION"));
        ClientConfig::new(ClientCapabilities::default(), me)
    }

    async fn on_tool_list_changed(&self, _: NotificationContext<RoleClient>) {
        self.changed.notify_one();
    }
}

type Tools = Vec<rmcp::model::Tool>;

async fn connect(
    server: &ToolServer,
    account: Option<&Account>,
) -> Result<(Connection, Tools), Problem> {
    let limit = if server.command.trim().is_empty() {
        ANSWER
    } else {
        START
    };
    let connect = async {
        let old = ClientLifecycleMode::Initialize;
        match open(server, account, old).await {
            // The version of 2026-07-28 has no such beginning any more, and a server does not have to
            // know the old one.
            Err(Failure::Refused) => {
                let preferred_versions = vec![ProtocolVersion::V_2026_07_28];
                let new = ClientLifecycleMode::Discover { preferred_versions };
                open(server, account, new).await
            }
            result => result,
        }
    };
    match timeout(limit, connect).await {
        Ok(Ok(connected)) => Ok(connected),
        Ok(Err(Failure::Refused)) => Err(Problem::Strange("it refuses both ways to begin")),
        Ok(Err(Failure::Problem(problem))) => Err(problem),
        Err(_) => Err(Problem::Silent),
    }
}

enum Failure {
    /// The server does not know this way to begin.
    Refused,
    Problem(Problem),
}

impl From<Problem> for Failure {
    fn from(problem: Problem) -> Self {
        Self::Problem(problem)
    }
}

async fn open(
    server: &ToolServer,
    account: Option<&Account>,
    lifecycle: ClientLifecycleMode,
) -> Result<(Connection, Tools), Failure> {
    let changed = Arc::new(Notify::new());
    let client = Client {
        changed: changed.clone(),
    };
    let newer = lifecycle != ClientLifecycleMode::Initialize;
    let (mut signed_in, mut stale) = (false, false);
    let (service, mut process) = if server.command.trim().is_empty() {
        let config = address(server)?;
        // The key that the user has given goes first.
        let user = match account {
            Some(account) if !has_key(server) => match account.client().await {
                // The tokens are for another service now. Without them, the server says what it wants.
                Err(Problem::NotRenewed) => {
                    stale = true;
                    None
                }
                user => user?,
            },
            _ => None,
        };
        signed_in = user.is_some();
        let service = match user {
            Some(user) => {
                let transport = StreamableHttpClientTransport::with_client(user, config);
                client.serve_with_lifecycle(transport, lifecycle).await
            }
            None => {
                let transport = StreamableHttpClientTransport::from_config(config);
                client.serve_with_lifecycle(transport, lifecycle).await
            }
        };
        (service, None)
    } else {
        let (mut process, output, input) = Process::start(server)?;
        let service = select! {
            service = client.serve_with_lifecycle((output, input), lifecycle) => service,
            // Some only start the real server and end, so this one has a little time left.
            code = async {
                let code = process.wait().await;
                sleep(LEFT).await;
                code
            } => return Err(Problem::Ended(code).into()),
        };
        (service, Some(process))
    };
    let refused = |problem| match or_sign_in(problem, server, signed_in) {
        // It can be down for now, and then the tokens work again later.
        Problem::NotAllowed(_) if stale => Problem::NotRenewed,
        problem => problem,
    };
    let service = match service {
        Ok(service) => service,
        Err(error) => {
            // The connection to a program that ends is lost first.
            let closed = !matches!(error, ClientInitializeError::JsonRpcError(_));
            if closed
                && let Some(process) = &mut process
                && let Some(code) = process.ended().await
            {
                return Err(Problem::Ended(code).into());
            }
            return Err(match error {
                ClientInitializeError::JsonRpcError(_) => Failure::Refused,
                error => refused(Problem::of(&error)).into(),
            });
        }
    };
    let listen = service.peer_info().is_some_and(|info| {
        let tools = info.capabilities.tools.as_ref();
        newer && tools.is_some_and(|tools| tools.list_changed == Some(true))
    });
    // Some only ask who it is now.
    let tools = service.list_all_tools().await.map_err(|error| {
        let problem = match &error {
            ServiceError::TransportSend(error) => Problem::of_sending(error.error.as_ref()),
            _ => None,
        };
        let problem = problem.map(refused);
        problem.unwrap_or(Problem::Strange(broken(&error)))
    })?;
    let connection = Connection {
        service,
        process,
        changed,
        listen,
        signed_in,
    };
    Ok((connection, tools))
}

/// The user has given what a sign-in would give.
fn has_key(server: &ToolServer) -> bool {
    server.headers.iter().any(|(name, value)| {
        name.trim().eq_ignore_ascii_case(AUTHORIZATION.as_str()) && !value.trim().is_empty()
    })
}

/// Whether a refusal means that the user should sign in, and not that a key is wrong.
fn or_sign_in(problem: Problem, server: &ToolServer, signed_in: bool) -> Problem {
    let Problem::NotAllowed(Refusal { unknown, challenge }) = &problem else {
        return problem;
    };
    // Any other header and the address can have a key, too.
    let bare = server.headers.values().all(|value| value.trim().is_empty());
    let bare = bare && !server.url.contains('?');
    let asks = challenge.as_ref();
    let asks = asks.is_some_and(|challenge| challenge.contains("resource_metadata"));
    if !has_key(server) && (signed_in || asks || *unknown && bare) {
        Problem::SignIn(challenge.clone())
    } else {
        problem
    }
}

fn address(server: &ToolServer) -> Result<StreamableHttpClientTransportConfig, Problem> {
    let url = server.url.trim();
    if url.is_empty() {
        return Err(Problem::Empty);
    }
    let parsed = reqwest::Url::parse(url).map_err(|_| Problem::BadAddress)?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(Problem::BadAddress);
    }
    let mut headers = HashMap::new();
    for (name, value) in &server.headers {
        let bad = || Problem::BadHeader(name.clone());
        let key = HeaderName::try_from(name.trim()).map_err(|_| bad())?;
        let mut value = HeaderValue::try_from(value.trim()).map_err(|_| bad())?;
        value.set_sensitive(true);
        headers.insert(key, value);
    }
    Ok(StreamableHttpClientTransportConfig::with_uri(url)
        .custom_headers(headers)
        // Another session can have other tools, so begin again with all of it.
        .reinit_on_expired_session(false))
}

impl Connection {
    /// Keep the tools up to date until the connection ends.
    async fn hold(self, shared: &Shared, stop: &CancellationToken) -> End {
        let Self {
            service,
            mut process,
            changed,
            listen: listens,
            ..
        } = self;
        let (peer, close) = (service.peer().clone(), service.cancellation_token());
        let mut closed = pin!(service.waiting());
        // This connection is what a retry until now has wanted.
        let _ = timeout(Duration::ZERO, shared.again.notified()).await;
        lock(&shared.browser).take();
        // But not one who wanted to sign out a moment ago.
        if shared.leave.load(SeqCst) {
            shared.again.notify_one();
        }
        let end = select! {
            _ = stop.cancelled() => End::Stopped,
            _ = shared.again.notified() => End::Again,
            _ = &mut closed => {
                // The connection to a program that ends is lost first.
                let mut sign = "it has closed the connection".into();
                if let Some(mut process) = process {
                    if let Some(code) = process.ended().await {
                        sign = ended(code);
                    }
                    process.end().await;
                }
                return End::Lost(sign);
            }
            sign = lose(&peer, shared, &mut process) => End::Lost(sign),
            never = update(&peer, shared, &changed) => match never {},
            never = listen(&peer, shared, &changed), if listens => match never {},
        };
        close.cancel();
        let _ = timeout(GOODBYE, closed).await;
        if let Some(process) = process {
            process.end().await;
        }
        end
    }
}

/// For the log: why a request to a server has brought nothing, without what the server says.
pub fn broken(error: &ServiceError) -> &'static str {
    match error {
        ServiceError::McpError(_) => "it answers with an error",
        ServiceError::TransportSend(_) => "the request does not get there",
        ServiceError::TransportClosed => "the connection is closed",
        ServiceError::UnexpectedResponse => "it answers something else",
        ServiceError::Cancelled { .. } => "the request is cancelled",
        ServiceError::Timeout { .. } => "it does not answer in time",
        _ => "the request fails",
    }
}

/// Return when the server is not there any more, with the sign of it.
async fn lose(peer: &Peer<RoleClient>, shared: &Shared, process: &mut Option<Process>) -> String {
    let mut checks = interval_at(tokio::time::Instant::now() + CHECK, CHECK);
    // Once after the computer has slept, not once for every minute of it.
    checks.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let elsewhere = process.is_none();
    let mut code = None;
    loop {
        let limit = select! {
            last = exit(process), if !elsewhere && code.is_none() => {
                code = Some(last);
                LEFT
            }
            _ = shared.check.notified() => ANSWER,
            _ = checks.tick(), if elsewhere => ANSWER,
        };
        let answer = timeout(limit, answers(peer)).await;
        // One that does one thing after the other only answers when a call has ended.
        if answer.is_err() && code.is_none() && shared.calls.load(SeqCst) > 0 {
            log::debug!("{}: no answer to a ping during a call", shared.name);
            continue;
        }
        if !answer.unwrap_or(false) {
            return code.map_or_else(|| "it does not answer a ping".into(), ended);
        }
    }
}

/// Get the tools again whenever they have changed.
async fn update(peer: &Peer<RoleClient>, shared: &Shared, changed: &Notify) -> Infallible {
    loop {
        changed.notified().await;
        let (mut pause, mut last) = (FIRST_PAUSE, None);
        let tools = loop {
            let why = match timeout(ANSWER, peer.list_all_tools()).await {
                Ok(Ok(tools)) => break tools,
                Ok(Err(error)) => broken(&error),
                Err(_) => "it does not answer in time",
            };
            let level = if last == Some(why) {
                log::Level::Debug
            } else {
                log::Level::Warn
            };
            last = Some(why);
            log::log!(
                level,
                "{}: cannot get its new tools, so the old ones stay: {why}, try again in {} s",
                shared.name,
                pause.as_secs()
            );
            // Another change is a reason to try at once.
            let _ = timeout(pause, changed.notified()).await;
            pause = (pause * 2).min(LONGEST_PAUSE);
        };
        log::debug!("{}: {} tools now", shared.name, tools.len());
        shared.offer(peer, tools);
    }
}

/// Listen for changes of the tools. Such a stream may end at any time, although the server is there.
async fn listen(peer: &Peer<RoleClient>, shared: &Shared, changed: &Notify) -> Infallible {
    let (mut pause, mut last) = (FIRST_PAUSE, None);
    loop {
        let begin = Instant::now();
        let filter = SubscriptionFilter::builder().tools_list_changed().build();
        match peer.listen(filter).await {
            Ok(mut news) => {
                last = None;
                // Something may have changed while nobody listened, and nothing has told the cache.
                peer.clear_response_cache().await;
                changed.notify_one();
                while let Ok(Some(_)) = news.next().await {
                    changed.notify_one();
                }
            }
            Err(error) => {
                let why = broken(&error);
                if last.replace(why) != Some(why) {
                    let name = &shared.name;
                    log::warn!("{name}: does not tell about changes of its tools: {why}");
                }
            }
        }
        if begin.elapsed() > CHECK {
            pause = FIRST_PAUSE;
        }
        sleep(pause).await;
        pause = (pause * 2).min(LONGEST_PAUSE);
    }
}

/// The sign of a server whose program has ended with this code.
fn ended(code: Option<i32>) -> String {
    format!("its program has ended with the code {code:?}")
}

async fn exit(process: &mut Option<Process>) -> Option<i32> {
    process.as_mut()?.wait().await
}

/// Whether the server is still there. An error that it sends is a sign of life, too.
async fn answers(peer: &Peer<RoleClient>) -> bool {
    let ping = ClientRequest::PingRequest(PingRequest::default());
    let answer = peer.send_request(ping).await;
    matches!(answer, Ok(_) | Err(ServiceError::McpError(_)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Servers;
    use nexus_core::{Cancel, Toolbox};
    use nexus_settings::SignIns;
    use std::{
        io::{BufRead, BufReader, Read, Write},
        net::TcpListener,
        thread,
    };

    fn nowhere() -> SignIns {
        SignIns::in_file("nowhere/config.json".as_ref())
    }

    /// The address of a server that does one thing after the other. Its tool takes this long.
    fn simple(tool: Duration) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = BufReader::new(stream.unwrap());
                let (mut size, mut line) = (0, String::new());
                let mut first = String::new();
                while stream.read_line(&mut line).unwrap() > 2 {
                    let low = line.to_lowercase();
                    if let Some(length) = low.strip_prefix("content-length:") {
                        size = length.trim().parse().unwrap();
                    }
                    if first.is_empty() {
                        first.clone_from(&line);
                    }
                    line.clear();
                }
                let mut body = vec![0; size];
                stream.read_exact(&mut body).unwrap();
                let request: Value = serde_json::from_slice(&body).unwrap_or_default();
                let answer = |result: Value| {
                    let body = json!({"jsonrpc": "2.0", "id": request["id"], "result": result});
                    ("200 OK", body.to_string())
                };
                let (status, body) = if !first.starts_with("POST") {
                    ("405 Method Not Allowed", String::new())
                } else {
                    match request["method"].as_str() {
                        Some("initialize") => answer(json!({
                            "protocolVersion": "2025-06-18",
                            "capabilities": {"tools": {}},
                            "serverInfo": {"name": "simple", "version": "1"}
                        })),
                        Some("tools/list") => answer(json!({"tools": [
                            {"name": "slow", "inputSchema": {"type": "object"}}]})),
                        Some("tools/call") => {
                            thread::sleep(tool);
                            answer(json!({"content": [{"type": "text", "text": "done"}]}))
                        }
                        Some("ping") => answer(json!({})),
                        _ => ("202 Accepted", String::new()),
                    }
                };
                let length = body.len();
                let reply = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {length}\r\nConnection: close\r\n\r\n{body}"
                );
                let _ = stream.get_mut().write_all(reply.as_bytes());
            }
        });
        url
    }

    #[test]
    fn a_busy_server_is_not_lost() {
        let server = ToolServer {
            url: simple(CHECK * 4),
            ..ToolServer::default()
        };
        let servers = Servers::new(nowhere());
        servers.set([("test".into(), server)].into());
        let begin = Instant::now();
        while servers.tools().is_empty() {
            assert!(begin.elapsed() < Duration::from_secs(10));
            thread::sleep(Duration::from_millis(10));
        }
        let result = servers.call("", "test__slow", &json!({}), &Cancel::default());
        assert_eq!(result.unwrap().text, "done");
        assert!(!servers.tools().is_empty());
    }

    #[test]
    fn nothing_starts_after_the_stop() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let server = ToolServer {
            command: "nexus-no-such-program".into(),
            ..ToolServer::default()
        };
        let off = ToolServer {
            enabled: false,
            ..server.clone()
        };
        let shared = Link::new("test", off, None, &nowhere(), || unreachable!()).shared;
        let stop = CancellationToken::new();
        stop.cancel();
        for _ in 0..30 {
            runtime.block_on(run(
                server.clone(),
                None,
                shared.clone(),
                stop.clone(),
                None,
            ));
            assert!(matches!(*lock(&shared.state), State::Off));
        }
    }
}
