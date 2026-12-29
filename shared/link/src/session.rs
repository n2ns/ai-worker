//! One session on the link: its registration, its events in their order, and its wait for messages.

use crate::{
    LinkError,
    connection::{Answer, Shared, answer},
};
use serde_json::{Value, json};
use std::{
    collections::HashSet,
    ops::ControlFlow,
    sync::{Arc, mpsc as std_mpsc},
    time::Duration,
};
use tokio::{
    runtime::Runtime,
    sync::{mpsc, oneshot},
    time::{Instant, sleep, sleep_until},
};

/// A link's answers do not carry the Retry-After of HTTP.
const RATE_LIMITED: Duration = Duration::from_secs(1);
/// Before a session is registered again that the Host refused or no longer knows.
const AGAIN: Duration = Duration::from_secs(5);

/// Who a session is.
#[derive(Clone, Debug)]
pub struct SessionInfo {
    /// Its kind of client, one that the Host knows (contract/hook.json).
    pub client: String,
    /// The same after a restart, to go on with the same session.
    pub id: String,
    /// Where it works, "" for nowhere.
    pub cwd: String,
    /// What the others see; an event with a `title` changes it.
    pub title: String,
}

/// What the Host tells a session.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SessionEvent {
    /// Online, for the first time or again. The text introduces the session and the others to a model.
    Registered { introduction: String },
    /// The Host does not take the session. It is tried again; told once until it succeeds.
    Refused(String),
    /// Something arrived.
    Wake(Wake),
    /// The session was ended at the Host (the tool go_offline). It does not come back.
    Offline,
}

/// Messages and notices for a session, which begin a turn: do what they ask, then send the event
/// `Stop`. Nothing further arrives before that.
///
/// Call [`Session::handled`] first, as soon as a crash of this program may no longer bring them again.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Wake {
    /// The text for the model.
    pub text: String,
    /// The messages in it, those of a meeting as `<meeting>/<number>`. Empty when the Host does not
    /// say; then a wake that is delivered again cannot be told from a new one.
    pub message_ids: Vec<String>,
    pub notice_ids: Vec<i64>,
    /// Those of `message_ids` that came before: the Host delivers an unconfirmed message again
    /// together with new ones.
    pub repeated: Vec<String>,
    dispatch: String,
}

enum Command {
    Event(String, Value, oneshot::Sender<Result<Value, LinkError>>),
    Call(
        Value,
        oneshot::Sender<Result<oneshot::Receiver<Answer>, LinkError>>,
    ),
    Handled(String),
    End(oneshot::Sender<Result<Value, LinkError>>),
}

/// A session of this program. Dropping it ends the session, without waiting for the Host.
pub struct Session {
    shared: Arc<Shared>,
    client: String,
    id: String,
    commands: mpsc::UnboundedSender<Command>,
}

impl Session {
    pub(crate) fn start(
        shared: Arc<Shared>,
        runtime: &Runtime,
        info: SessionInfo,
    ) -> (Self, std_mpsc::Receiver<SessionEvent>) {
        let (commands, received) = mpsc::unbounded_channel();
        let (events, receiver) = std_mpsc::channel();
        let session = Self {
            shared: shared.clone(),
            client: info.client.clone(),
            id: info.id.clone(),
            commands,
        };
        let actor = Actor {
            shared,
            info,
            events,
            registered: 0,
            known: false,
            refused: false,
            busy: false,
            touched: false,
            retry: None,
            unconfirmed: None,
            handed: HashSet::new(),
        };
        runtime.spawn(actor.run(received));
        (session, receiver)
    }

    /// The name of the session at the Host, as `send` and `assign_task` take it.
    pub fn address(&self) -> String {
        format!("{}:{}", self.client, self.id)
    }

    fn command<T>(
        &self,
        command: impl FnOnce(oneshot::Sender<T>) -> Command,
    ) -> Result<T, LinkError> {
        let (sender, receiver) = oneshot::channel();
        let _ = self.commands.send(command(sender));
        receiver.blocking_recv().map_err(|_| LinkError::Ended)
    }

    /// Send an event of contract/hook.json, such as `UserPromptSubmit` when a turn begins,
    /// `PostToolUse` during it and `Stop` when it ends; `extra` is an object with more fields of
    /// its input, or null. Returns the output of the Host, whose `additionalContext` is for the model.
    ///
    /// `Stop` always ends the turn: what arrived during it comes as a [`Wake`], which is confirmed.
    /// `SessionStart`, `SessionEnd`, `BackgroundWait` and `WakeResult` are sent by the library.
    pub fn event(&self, name: &str, extra: Value) -> Result<Value, LinkError> {
        self.command(|reply| Command::Event(name.into(), extra, reply))?
    }

    /// Call a tool of the Host as this session and return its result. It is never sent twice.
    pub fn call(&self, tool: &str, args: Value) -> Result<Value, LinkError> {
        let body = self.request(tool, args);
        let asked = self.command(|reply| Command::Call(body, reply))??;
        Ok(answer(asked.blocking_recv())?["result"].take())
    }

    fn request(&self, tool: &str, args: Value) -> Value {
        let caller = json!({"client": self.client, "sessionId": self.id});
        json!({"tool": tool, "args": args, "caller": caller})
    }

    /// Leave a call at the relay, which keeps it until the Host has done it, now or some day. When this
    /// returns without an error, the relay has it; after any other end it can be left again with the same
    /// `request`. The Host must have registered this session before. The answer comes as
    /// [`crate::Roaming::Answer`].
    pub fn leave(
        &self,
        relay: &str,
        request: &str,
        tool: &str,
        args: Value,
    ) -> Result<(), LinkError> {
        let later = json!({"requestId": request, "call": self.request(tool, args)});
        match answer(
            self.shared
                .ask_relay(relay, "later", later)?
                .blocking_recv(),
        ) {
            Err(LinkError::Refused { status: 202, .. }) => Ok(()),
            other => other.map(drop),
        }
    }

    /// Record that the messages of a wake are handled, so that they never come again, and then
    /// confirm them to the Host. On an error nothing is recorded.
    pub fn handled(&self, wake: &Wake) -> Result<(), LinkError> {
        let keys = keys(&self.address(), &wake.message_ids, &wake.notice_ids);
        self.shared.handled.lock().unwrap().add(&keys)?;
        // If this does not reach the Host, the wake comes again and is confirmed then.
        let _ = self.commands.send(Command::Handled(wake.dispatch.clone()));
        Ok(())
    }

    /// End the session. It is gone here even when the Host could not be told, which then
    /// takes it for offline a minute after the link ended.
    pub fn end(self) -> Result<(), LinkError> {
        self.command(Command::End)?.map(|_| ())
    }
}

/// Several sessions can get the same broadcast.
fn keys(session: &str, messages: &[String], notices: &[i64]) -> Vec<String> {
    let messages = messages.iter().map(|id| format!("{session} {id}"));
    let notices = notices.iter().map(|id| format!("{session} notice {id}"));
    messages.chain(notices).collect()
}

struct Actor {
    shared: Arc<Shared>,
    info: SessionInfo,
    events: std_mpsc::Sender<SessionEvent>,
    /// The connection it is registered on.
    registered: u64,
    /// It was registered before.
    known: bool,
    refused: bool,
    /// In a turn: the Host delivers nothing, so there is no wait.
    busy: bool,
    /// An event was sent since the wait began: the Host may have ended it for that.
    touched: bool,
    /// Neither register nor wait before this time.
    retry: Option<Instant>,
    /// The last wake that the Host has no word about, and its keys.
    unconfirmed: Option<(String, Vec<String>)>,
    /// What the caller was given and has not handled yet.
    handed: HashSet<String>,
}

impl Actor {
    async fn run(mut self, mut commands: mpsc::UnboundedReceiver<Command>) {
        let mut epochs = self.shared.epoch.subscribe();
        let mut wait: Option<oneshot::Receiver<Answer>> = None;
        loop {
            let epoch = *epochs.borrow_and_update();
            if epoch != 0 && self.retry.is_none() {
                if self.registered != epoch {
                    self.register(epoch).await;
                }
                if self.registered == epoch && !self.busy && wait.is_none() {
                    self.touched = false;
                    wait = self.ask("BackgroundWait", json!({})).ok();
                }
            }
            let flow = tokio::select! {
                command = commands.recv() => self.command(command).await,
                _ = epochs.changed() => {
                    self.retry = None;
                    ControlFlow::Continue(())
                }
                got = async { wait.as_mut().unwrap().await }, if wait.is_some() => {
                    wait = None;
                    match got {
                        Ok(got) => self.waited(got).await,
                        Err(_) => ControlFlow::Continue(()), // the connection ended
                    }
                }
                _ = sleep_until(self.retry.unwrap_or_else(Instant::now)), if self.retry.is_some() => {
                    self.retry = None;
                    ControlFlow::Continue(())
                }
            };
            if flow.is_break() {
                return;
            }
        }
    }

    fn ask(&self, name: &str, mut input: Value) -> Result<oneshot::Receiver<Answer>, LinkError> {
        input["hook_event_name"] = name.into();
        input["session_id"] = self.info.id.clone().into();
        let hook = json!({"client": self.info.client, "input": input});
        self.shared.ask("hook", hook)
    }

    /// Send an event and return its output. The Host did nothing yet when it answers 429.
    async fn send(&self, name: &str, input: Value) -> Result<Value, LinkError> {
        loop {
            match answer(self.ask(name, input.clone())?.await) {
                Err(LinkError::Refused { status: 429, .. }) => sleep(RATE_LIMITED).await,
                other => return other.map(|mut body| body["output"].take()),
            }
        }
    }

    /// An event of the conversation says where it runs.
    async fn event(&mut self, name: &str, extra: Value) -> Result<Value, LinkError> {
        if let Some(title) = extra["title"].as_str() {
            self.info.title = title.into();
        }
        let mut input = json!({
            "cwd": self.info.cwd,
            "title": self.info.title,
            "machine": machine(),
        });
        if let (Some(input), Value::Object(extra)) = (input.as_object_mut(), extra) {
            input.extend(extra);
        }
        self.touched = true;
        match name {
            "UserPromptSubmit" | "PostToolUse" => self.busy = true,
            "Stop" => {
                self.busy = false;
                // Else the Host may hold the Stop with messages that nobody confirms.
                input["stop_hook_active"] = true.into();
            }
            _ => {}
        }
        self.send(name, input).await
    }

    async fn register(&mut self, epoch: u64) {
        let source = if self.known { "resume" } else { "startup" };
        match self.event("SessionStart", json!({"source": source})).await {
            Ok(output) => {
                self.registered = epoch;
                self.known = true;
                self.refused = false;
                let text = &output["hookSpecificOutput"]["additionalContext"];
                let introduction = text.as_str().unwrap_or_default().into();
                let _ = self.events.send(SessionEvent::Registered { introduction });
            }
            // The Host has just left the relay.
            Err(LinkError::Refused { status: 503, .. }) => {
                self.retry = Some(Instant::now() + AGAIN);
            }
            Err(LinkError::Refused { error, .. }) => {
                self.retry = Some(Instant::now() + AGAIN);
                if !self.refused {
                    self.refused = true;
                    let _ = self.events.send(SessionEvent::Refused(error));
                }
            }
            Err(_) => {} // the connection ended
        }
    }

    async fn command(&mut self, command: Option<Command>) -> ControlFlow<()> {
        match command {
            Some(Command::Event(name, extra, reply)) => {
                let _ = reply.send(self.event(&name, extra).await);
            }
            Some(Command::Call(body, reply)) => {
                let _ = reply.send(self.shared.ask("call", body));
            }
            Some(Command::Handled(dispatch)) => {
                let confirm = self.unconfirmed.as_ref().is_some_and(|(id, keys)| {
                    *id == dispatch || (!keys.is_empty() && self.all_handled(keys))
                });
                if confirm {
                    self.confirm().await;
                }
            }
            Some(Command::End(reply)) => {
                let _ = reply.send(self.event("SessionEnd", Value::Null).await);
                return ControlFlow::Break(());
            }
            None => {
                let _ = self.event("SessionEnd", Value::Null).await;
                return ControlFlow::Break(());
            }
        }
        ControlFlow::Continue(())
    }

    fn all_handled(&self, keys: &[String]) -> bool {
        let handled = self.shared.handled.lock().unwrap();
        keys.iter().all(|key| handled.has(key))
    }

    async fn confirm(&mut self) {
        if let Some((dispatch, _)) = self.unconfirmed.take() {
            let result = json!({"dispatch_id": dispatch, "ok": true});
            // If this is lost, the wake comes again and is known.
            let _ = self.send("WakeResult", result).await;
        }
    }

    async fn waited(&mut self, got: Answer) -> ControlFlow<()> {
        let output = match answer(Ok(got)) {
            Ok(mut body) => body["output"].take(),
            Err(LinkError::Refused { status: 429, .. }) => {
                self.retry = Some(Instant::now() + RATE_LIMITED);
                return ControlFlow::Continue(());
            }
            Err(_) => Value::Null,
        };
        if output["wake"].is_string() {
            self.woken(&output).await;
        } else if output["offline"] == true {
            let _ = self.events.send(SessionEvent::Offline);
            return ControlFlow::Break(());
        } else if output["timeout"] != true && !self.touched {
            // The Host does not count the session as online any more.
            self.registered = 0;
            self.retry = Some(Instant::now() + AGAIN);
        }
        ControlFlow::Continue(())
    }

    async fn woken(&mut self, output: &Value) {
        let ids = |name: &str| output[name].as_array().cloned().unwrap_or_default();
        let text = |value: &Value| value.as_str().unwrap_or_default().to_owned();
        let message_ids: Vec<String> = ids("messageIds").iter().map(text).collect();
        let notice_ids: Vec<i64> = ids("noticeIds").iter().filter_map(Value::as_i64).collect();
        let dispatch = text(&output["dispatchId"]);
        let session = format!("{}:{}", self.info.client, self.info.id);
        let keys = keys(&session, &message_ids, &notice_ids);
        self.unconfirmed = Some((dispatch.clone(), keys.clone()));
        if !keys.is_empty() && self.all_handled(&keys) {
            self.confirm().await;
            if !self.busy {
                // For the Host the wake began a turn.
                let _ = self.event("Stop", Value::Null).await;
            }
            return;
        }
        self.busy = true;
        let (new, repeated) = {
            let handled = self.shared.handled.lock().unwrap();
            self.handed.retain(|key| !handled.has(key));
            let came = |key: &String| handled.has(key) || self.handed.contains(key);
            let new = keys.is_empty() || !keys.iter().all(came);
            // The keys begin with those of the messages, in their order.
            let repeated = message_ids.iter().zip(&keys).filter(|(_, key)| came(key));
            (new, repeated.map(|(id, _)| id.clone()).collect())
        };
        if new {
            self.handed.extend(keys);
            let _ = self.events.send(SessionEvent::Wake(Wake {
                text: text(&output["wake"]),
                message_ids,
                notice_ids,
                repeated,
                dispatch,
            }));
        }
    }
}

/// Where this program runs (hookMachine in contract/hook.json).
pub(crate) fn machine() -> Value {
    let hostname = gethostname::gethostname().to_string_lossy().into_owned();
    let hostname = hostname.trim_end_matches(".local");
    let distribution = std::env::var("WSL_DISTRO_NAME").unwrap_or_default();
    let (platform, environment) = if cfg!(windows) {
        ("win32", "")
    } else if cfg!(target_os = "macos") {
        ("darwin", "")
    } else if distribution.is_empty() {
        ("linux", "")
    } else {
        ("wsl", &*distribution)
    };
    json!({
        "hostname": if hostname.is_empty() { "unknown" } else { hostname },
        "platform": platform,
        "environment": environment,
        "utcOffset": chrono::Local::now().offset().local_minus_utc() / 60,
    })
}
