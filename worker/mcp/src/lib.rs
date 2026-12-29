//! The tools of the user: a client for servers that speak the Model Context Protocol (MCP).

mod link;
mod names;
mod problem;
mod process;
mod sign_in;
mod text;

use link::Link;
use nexus_core::{Cancel, Error, Output, SPEECH, Tool, Toolbox, pace};
use nexus_language::tr;
use nexus_settings::{SignIns, ToolServer};
use rmcp::{ServiceError, model::CallToolRequestParams};
use serde_json::Value;
use std::{
    collections::BTreeMap,
    sync::{
        Arc, Mutex, MutexGuard, OnceLock,
        mpsc::{RecvTimeoutError, channel},
    },
    time::{Duration, Instant},
};
use tokio::{
    runtime::{Builder, Runtime},
    task::{AbortHandle, JoinHandle},
    time::timeout,
};

/// No tool may take longer.
const LONGEST: Duration = Duration::from_secs(5 * 60);
const SLOW: Duration = Duration::from_secs(5);
/// How often to look for a cancellation.
const LOOK: Duration = Duration::from_millis(30);
/// How long the programs may take to end when this one does. After that they are killed.
const GOODBYE: Duration = Duration::from_secs(4);

/// How a server is doing, for the window.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Status {
    Off,
    Connecting,
    Ready {
        /// What it offers, by its own names for it.
        tools: Vec<String>,
        /// With the sign-in of the user.
        signed_in: bool,
    },
    /// Why it cannot be used, as a text for the user.
    Failed(String),
    /// The user has to sign in. With what went wrong before, as a text for the user, or nothing.
    SignedOut(String),
    /// The user is doing that in the browser.
    SigningIn,
}

/// The connections to all servers. Clones share them, and they end with the last one.
#[derive(Clone)]
pub struct Servers(Arc<Inner>);

struct Inner {
    sign_ins: SignIns,
    links: Mutex<Links>,
    /// Without any server, there is none.
    runtime: OnceLock<Runtime>,
}

#[derive(Default)]
struct Links {
    all: BTreeMap<String, Link>,
    /// The servers that were removed, until they have ended.
    leaving: Vec<JoinHandle<()>>,
    /// No more servers after [`Servers::end`].
    ended: bool,
}

impl Inner {
    fn runtime(&self) -> &Runtime {
        self.runtime.get_or_init(|| {
            let mut builder = Builder::new_multi_thread();
            let builder = builder.worker_threads(1).thread_name("mcp").enable_all();
            builder.build().expect("the system starts threads")
        })
    }

    fn end(&self) {
        let tasks: Vec<_> = {
            let mut links = lock(&self.links);
            links.ended = true;
            let all = std::mem::take(&mut links.all);
            let tasks = all.into_values().filter_map(Link::stop);
            tasks.chain(links.leaving.drain(..)).collect()
        };
        if tasks.is_empty() {
            return;
        }
        let aborts: Vec<_> = tasks.iter().map(JoinHandle::abort_handle).collect();
        let (send, ended) = channel::<()>();
        self.runtime().spawn(async move {
            for task in tasks {
                let _ = task.await;
            }
            drop(send);
        });
        if ended.recv_timeout(GOODBYE) == Err(RecvTimeoutError::Timeout) {
            // This drops the connections, which kills their programs.
            aborts.iter().for_each(AbortHandle::abort);
            let _ = ended.recv_timeout(Duration::from_millis(200));
        }
    }
}

impl Servers {
    /// None yet. The sign-ins of the user are kept there.
    pub fn new(sign_ins: SignIns) -> Self {
        Self(Arc::new(Inner {
            sign_ins,
            links: Mutex::default(),
            runtime: OnceLock::new(),
        }))
    }

    /// Use these servers from now on, by their names. This returns at once. Those that did not change
    /// stay connected.
    pub fn set(&self, servers: BTreeMap<String, ToolServer>) {
        let mut links = lock(&self.0.links);
        if links.ended {
            return;
        }
        let runtime = || self.0.runtime().handle().clone();
        let mut old = std::mem::take(&mut links.all);
        for (name, server) in servers {
            let link = match old.remove(&name) {
                Some(link) if link.server == server => link,
                before => {
                    // The new one starts when the old one has ended, because both may need the same
                    // file or port.
                    let before = before.and_then(|link| {
                        if link.server.url == server.url {
                            link.stop()
                        } else {
                            link.remove(runtime)
                        }
                    });
                    Link::new(&name, server, before, &self.0.sign_ins, runtime)
                }
            };
            links.all.insert(name, link);
        }
        links.leaving.retain(|task| !task.is_finished());
        let old = old.into_values();
        links
            .leaving
            .extend(old.filter_map(|link| link.remove(runtime)));
    }

    /// Disconnect from all servers and wait until the programs that were started for them have ended.
    /// Later calls of [`Servers::set`] do nothing.
    pub fn end(&self) {
        self.0.end();
    }

    /// Connect to this one again, for example after a failure.
    pub fn retry(&self, name: &str) {
        if let Some(link) = lock(&self.0.links).all.get(name) {
            link.retry();
        }
    }

    /// Let the user sign in to this one, if it asks for that. `browser` shows an address there, and is
    /// called in another thread. Afterwards it connects by itself.
    pub fn sign_in(
        &self,
        name: &str,
        browser: impl FnOnce(&str) -> Result<(), Error> + Send + 'static,
    ) {
        if let Some(link) = lock(&self.0.links).all.get(name) {
            link.sign_in(Box::new(browser));
        }
    }

    pub fn cancel_sign_in(&self, name: &str) {
        if let Some(link) = lock(&self.0.links).all.get(name) {
            link.cancel_sign_in();
        }
    }

    /// Delete the sign-in to this one, and connect without it.
    pub fn sign_out(&self, name: &str) {
        if let Some(link) = lock(&self.0.links).all.get(name) {
            link.sign_out();
        }
    }

    pub fn status(&self) -> BTreeMap<String, Status> {
        let links = lock(&self.0.links);
        let status = links
            .all
            .iter()
            .map(|(name, link)| (name.clone(), link.status()));
        status.collect()
    }
}

impl Toolbox for Servers {
    fn tools(&self) -> Vec<Tool> {
        let links = lock(&self.0.links);
        links.all.values().flat_map(Link::tools).collect()
    }

    fn guides(&self) -> Vec<String> {
        let links = lock(&self.0.links);
        links.all.values().filter_map(Link::guide).collect()
    }

    fn call(
        &self,
        session: &str,
        name: &str,
        arguments: &Value,
        cancel: &Cancel,
    ) -> Result<Output, Error> {
        let found = {
            let links = lock(&self.0.links);
            links.all.values().find_map(|link| link.find(name))
        };
        let Some(found) = found else {
            let links = lock(&self.0.links);
            let states: Vec<_> = links.all.values().map(Link::state).collect();
            // The model may have made up the name, so it can be anything.
            log::warn!("no server has the tool that is asked for now, {states:?}");
            log::warn!(target: SPEECH, "no server has the tool {name}");
            return Err(tr!("现在没有工具 {name}", "There is no tool {name} now").into());
        };
        let arguments = match arguments {
            Value::Object(arguments) => arguments.clone(),
            Value::Null => Default::default(),
            _ => return Err(tr!("参数要是一个对象", "The arguments must be an object").into()),
        };
        let _running = found.shared.begin();
        let (peer, tool) = (found.peer, found.tool);
        let mut request = CallToolRequestParams::new(tool.clone()).with_arguments(arguments);
        // A server can tell the tasks apart by it, and knows them from the hooks. Codex calls it the same.
        request.meta = serde_json::from_value(serde_json::json!({"sessionId": session})).ok();
        if cancel.cancelled() {
            return Err(tr!("已取消", "Cancelled").into());
        }
        let begin = Instant::now();
        let (send, result) = channel();
        // The caller can belong to another runtime, so only wait for the channel.
        let task = self.0.runtime().spawn(async move {
            let _ = send.send(timeout(LONGEST, peer.call_tool(request)).await);
        });
        let result = loop {
            match result.recv_timeout(LOOK) {
                Ok(result) => break result,
                Err(RecvTimeoutError::Timeout) if !cancel.cancelled() => {}
                Err(_) => {
                    // This also tells the server.
                    task.abort();
                    log::debug!("{}: {tool} is cancelled", found.server);
                    return Err(tr!("已取消", "Cancelled").into());
                }
            }
        };
        let took = begin.elapsed();
        let (outcome, result): (String, _) = match result {
            Ok(Ok(result)) if result.is_error == Some(true) => {
                ("reports an error".into(), Err(text::of(&result).text))
            }
            Ok(Ok(result)) => ("answers".into(), Ok(text::of(&result))),
            Ok(Err(ServiceError::McpError(error))) => {
                let outcome = format!("is refused with the code {}", error.code.0);
                (outcome, Err(text::cut(&error.message)))
            }
            Ok(Err(error)) => {
                found.shared.check();
                let text = tr!("和工具的连接断了", "The connection to the tool was lost");
                (format!("is lost, {}", link::broken(&error)), Err(text))
            }
            Err(_) => {
                found.shared.check();
                let text = tr!("工具太久没有结果", "The tool took too long");
                ("does not end".into(), Err(text))
            }
        };
        let level = if result.is_err() {
            log::Level::Warn
        } else {
            pace(took, SLOW)
        };
        let (server, ms) = (found.server, took.as_millis());
        log::log!(level, "{server}: {tool} {outcome} after {ms} ms");
        result.map_err(Into::into)
    }
}

impl Drop for Inner {
    fn drop(&mut self) {
        self.end();
        if let Some(runtime) = self.runtime.take() {
            runtime.shutdown_background();
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|error| error.into_inner())
}
