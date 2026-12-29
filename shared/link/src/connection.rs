//! The one WebSocket: requests and their answers, watches, beats and reconnection.

use crate::{Config, LinkError, LinkState, WatchEvent, handled::Handled};
use futures_util::{SinkExt, StreamExt};
use rustls::{ClientConfig, RootCertStore};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex, OnceLock, mpsc as std_mpsc},
    time::Duration,
};
use tokio::{
    net::TcpStream,
    sync::{Notify, mpsc, oneshot, watch},
    time::{Instant, MissedTickBehavior, interval, sleep, timeout},
};
use tokio_tungstenite::{
    Connector, MaybeTlsStream, WebSocketStream, connect_async_tls_with_config,
    tungstenite::{
        Error, Message,
        client::IntoClientRequest,
        http::{HeaderValue, header::AUTHORIZATION},
        protocol::WebSocketConfig,
    },
};

const BEAT: Duration = Duration::from_secs(15);
const SILENCE: Duration = Duration::from_secs(45);
/// How long an answer may take where the connection may be dead.
const AT_ONCE: Duration = Duration::from_secs(3);
const CONNECT: Duration = Duration::from_secs(10);
/// maxBodyBytes in contract/errors.json.
const MAX_FRAME: usize = 16 * 1024 * 1024;

pub(crate) struct Answer {
    pub status: u16,
    pub body: Value,
}

/// The body of an answer with status 200.
pub(crate) fn answer(got: Result<Answer, oneshot::error::RecvError>) -> Result<Value, LinkError> {
    match got {
        Ok(Answer { status: 200, body }) => Ok(body),
        Ok(Answer { status, body }) => Err(LinkError::Refused {
            status,
            error: body["error"].as_str().unwrap_or_default().into(),
        }),
        Err(_) => Err(LinkError::Lost),
    }
}

pub(crate) fn items(mut body: Value) -> Vec<(String, Value)> {
    let items = body["items"].as_array_mut().map(std::mem::take);
    items
        .unwrap_or_default()
        .into_iter()
        .filter_map(|mut item| Some((item["key"].as_str()?.to_owned(), item["value"].take())))
        .collect()
}

pub(crate) enum Waiting {
    Request(oneshot::Sender<Answer>),
    Watch(u64),
}

struct Open {
    /// Of the connection. Several can be there at a time, see [`Shared::connected`].
    number: u64,
    frames: mpsc::UnboundedSender<String>,
    waiting: HashMap<u64, Waiting>,
}

impl Open {
    fn new(number: u64, frames: mpsc::UnboundedSender<String>) -> Self {
        let waiting = HashMap::new();
        Self {
            number,
            frames,
            waiting,
        }
    }

    fn send(
        &mut self,
        id: u64,
        kind: &str,
        body: Value,
        waiting: Waiting,
    ) -> Result<(), LinkError> {
        let frame = json!({"id": id, kind: body}).to_string();
        if frame.len() > MAX_FRAME {
            return Err(LinkError::TooLarge);
        }
        self.waiting.insert(id, waiting);
        // When the connection is just ending, `disconnected` drops what waits.
        let _ = self.frames.send(frame);
        Ok(())
    }
}

struct Watcher {
    id: u64,
    module: String,
    prefix: String,
    /// The Host has answered on this connection: changes from here on follow its answer.
    live: bool,
    events: std_mpsc::Sender<WatchEvent>,
}

#[derive(Default)]
struct State {
    /// The way to the Host.
    open: Option<Open>,
    /// The address of the relay and the connection to it, whether the Host is there or not, for what the
    /// relay does itself.
    relay: Option<(String, Open)>,
    /// Those that another one has replaced, until their last answers are here.
    leaving: Vec<Open>,
    closed: bool,
    last_id: u64,
    watchers: Vec<Watcher>,
}

impl State {
    fn send(&mut self, kind: &str, body: Value, waiting: Waiting) -> Result<(), LinkError> {
        let open = self.open.as_mut().ok_or(LinkError::NotConnected)?;
        self.last_id += 1;
        open.send(self.last_id, kind, body, waiting)
    }

    fn answered(&mut self, id: u64) -> Option<Waiting> {
        let relay = self.relay.iter_mut().map(|(_, open)| open);
        let present = self.open.iter_mut().chain(relay);
        let mut all = present.chain(&mut self.leaving);
        let waiting = all.find_map(|open| open.waiting.remove(&id));
        self.leaving.retain(|open| !open.waiting.is_empty());
        waiting
    }
}

pub(crate) struct Shared {
    state: Mutex<State>,
    /// The number of the present connection, 0 while there is none.
    pub epoch: watch::Sender<u64>,
    pub handled: Mutex<Handled>,
}

impl Shared {
    pub fn new(handled: Handled) -> Self {
        Self {
            state: Mutex::default(),
            epoch: watch::Sender::new(0),
            handled: Mutex::new(handled),
        }
    }

    /// Send a request. Its answer never comes if the connection ends first.
    pub fn ask(&self, kind: &str, body: Value) -> Result<oneshot::Receiver<Answer>, LinkError> {
        let (sender, receiver) = oneshot::channel();
        let mut state = self.state.lock().unwrap();
        state.send(kind, body, Waiting::Request(sender))?;
        Ok(receiver)
    }

    /// As [`Shared::ask`], but the relay itself answers, if it is this one.
    pub fn ask_relay(
        &self,
        relay: &str,
        kind: &str,
        body: Value,
    ) -> Result<oneshot::Receiver<Answer>, LinkError> {
        let (sender, receiver) = oneshot::channel();
        let mut state = self.state.lock().unwrap();
        state.last_id += 1;
        let id = state.last_id;
        let present = state.relay.as_mut().filter(|(url, _)| url == relay);
        let (_, open) = present.ok_or(LinkError::NotConnected)?;
        open.send(id, kind, body, Waiting::Request(sender))?;
        Ok(receiver)
    }

    /// Tell this relay something that it does not answer.
    pub fn tell_relay(&self, relay: &str, frame: Value) -> Result<(), LinkError> {
        let state = self.state.lock().unwrap();
        let present = state.relay.as_ref().filter(|(url, _)| url == relay);
        let (_, open) = present.ok_or(LinkError::NotConnected)?;
        let _ = open.frames.send(frame.to_string());
        Ok(())
    }

    pub fn watch(&self, module: &str, prefix: &str) -> std_mpsc::Receiver<WatchEvent> {
        let (events, receiver) = std_mpsc::channel();
        let mut state = self.state.lock().unwrap();
        state.last_id += 1;
        let watcher = Watcher {
            id: state.last_id,
            module: module.into(),
            prefix: prefix.into(),
            live: false,
            events,
        };
        ask_watch(&mut state, &watcher);
        state.watchers.push(watcher);
        receiver
    }

    /// The Host is there on this connection. One that was there before goes on until the answers to its
    /// requests are here. False if the link was dropped meanwhile.
    pub fn connected(&self, frames: mpsc::UnboundedSender<String>, number: u64) -> bool {
        let mut state = self.state.lock().unwrap();
        if state.closed {
            return false;
        }
        if let Some(mut before) = state.open.replace(Open::new(number, frames)) {
            let request = |_: &u64, it: &mut Waiting| matches!(it, Waiting::Request(_));
            before.waiting.retain(request);
            if !before.waiting.is_empty() {
                state.leaving.push(before);
            }
        }
        state.relay.take_if(|(_, it)| it.number != number);
        let watchers = std::mem::take(&mut state.watchers);
        for watcher in &watchers {
            ask_watch(&mut state, watcher);
        }
        state.watchers = watchers;
        self.epoch.send_replace(number);
        true
    }

    /// The relay at `url` is there on this connection, instead of the one before.
    pub fn relay(&self, url: String, frames: mpsc::UnboundedSender<String>, number: u64) {
        let mut state = self.state.lock().unwrap();
        if !state.closed {
            state.relay = Some((url, Open::new(number, frames)));
        }
    }

    /// Whether this is the connection to the relay, and in use.
    pub fn has_relay(&self, number: u64) -> bool {
        let state = self.state.lock().unwrap();
        state
            .relay
            .as_ref()
            .is_some_and(|(_, it)| it.number == number)
    }

    /// The Host is not there any more, although this connection can go on.
    pub fn away(&self, number: u64) {
        let mut state = self.state.lock().unwrap();
        if state.open.as_ref().is_some_and(|it| it.number == number) {
            state.open = None;
            for watcher in &mut state.watchers {
                watcher.live = false;
            }
            self.epoch.send_replace(0);
        }
    }

    /// This connection has ended, or has to end.
    pub fn disconnected(&self, number: u64) {
        self.away(number);
        let mut state = self.state.lock().unwrap();
        state.relay.take_if(|(_, it)| it.number == number);
        state.leaving.retain(|it| it.number != number);
    }

    pub fn close(&self) {
        let mut state = self.state.lock().unwrap();
        *state = State {
            closed: true,
            ..State::default()
        };
        self.epoch.send_replace(0);
    }

    /// Returns a frame that is not for the requests and watches.
    fn received(&self, number: u64, text: &str) -> Option<Value> {
        let mut frame = serde_json::from_str::<Value>(text).ok()?;
        let mut state = self.state.lock().unwrap();
        if let Some(id) = frame["id"].as_u64() {
            let waiting = state.answered(id);
            let got = Answer {
                status: frame["status"].as_u64().unwrap_or_default() as u16,
                body: frame["body"].take(),
            };
            match waiting {
                Some(Waiting::Request(sender)) => {
                    let _ = sender.send(got);
                }
                Some(Waiting::Watch(id)) => {
                    let at = state.watchers.iter().position(|w| w.id == id)?;
                    let watcher = &mut state.watchers[at];
                    let event = match answer(Ok(got)) {
                        Ok(body) => {
                            watcher.live = true;
                            WatchEvent::All(items(body))
                        }
                        Err(why) => WatchEvent::Refused(why.to_string()),
                    };
                    if watcher.events.send(event).is_err() {
                        state.watchers.remove(at);
                    }
                }
                None => {}
            }
        } else if let Some(change) = frame.get_mut("changed") {
            if state.open.as_ref().is_none_or(|it| it.number != number) {
                return None; // The new connection has told it.
            }
            // The Host tells a link each change once, however many of its watches cover it.
            let (module, key) = (change["module"].take(), change["key"].take());
            let key = key.as_str()?;
            let event = if change["deleted"] == true {
                WatchEvent::Deleted { key: key.into() }
            } else {
                let value = change["value"].take();
                WatchEvent::Put {
                    key: key.into(),
                    value,
                }
            };
            state.watchers.retain(|w| {
                !w.live
                    || module != *w.module
                    || !key.starts_with(&w.prefix)
                    || w.events.send(event.clone()).is_ok()
            });
        } else {
            return Some(frame);
        }
        None
    }
}

fn ask_watch(state: &mut State, watcher: &Watcher) {
    let data = json!({"module": watcher.module, "op": "watch", "key": watcher.prefix});
    // Without a connection, the next one asks.
    let _ = state.send("data", data, Waiting::Watch(watcher.id));
}

pub(crate) async fn run(shared: Arc<Shared>, config: Config, states: std_mpsc::Sender<LinkState>) {
    let url = format!("ws://{}/api/link", config.address);
    let mut pause = config.reconnect_min;
    let mut epoch = 0;
    let mut told = false;
    loop {
        let why = match connect(&url, None).await {
            Ok(socket) => {
                let (sender, frames) = mpsc::unbounded_channel();
                epoch += 1;
                let weak = sender.downgrade();
                if !shared.connected(sender, epoch) {
                    return;
                }
                let _ = states.send(LinkState::Connected);
                told = false;
                let begin = Instant::now();
                let line = Line::new(epoch, weak);
                let why = serve(&shared, socket, frames, &line, |_| None).await;
                shared.disconnected(epoch);
                // A Host that ends every connection at once is left alone longer and longer.
                if begin.elapsed() >= config.reconnect_max {
                    pause = config.reconnect_min;
                }
                why
            }
            Err(Refusal { why, .. }) => why,
        };
        if !told {
            told = true;
            let _ = states.send(LinkState::Disconnected { why });
        }
        sleep(pause).await;
        pause = (pause * 2).min(config.reconnect_max);
    }
}

pub(crate) type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

/// Why there is no connection.
pub(crate) struct Refusal {
    /// The status of the answer, if there was one.
    pub status: Option<u16>,
    pub why: String,
}

/// The same certificates on all systems: a program cannot read those of a phone.
fn trust() -> Connector {
    static TRUST: OnceLock<Arc<ClientConfig>> = OnceLock::new();
    let trust = TRUST.get_or_init(|| {
        let roots = RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let config = ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .expect("the provider has them all")
            .with_root_certificates(roots)
            .with_no_client_auth();
        Arc::new(config)
    });
    Connector::Rustls(trust.clone())
}

pub(crate) async fn connect(url: &str, token: Option<&str>) -> Result<Socket, Refusal> {
    let refusal = |why: String| Refusal { status: None, why };
    let mut request = url
        .into_client_request()
        .map_err(|e| refusal(e.to_string()))?;
    if let Some(token) = token {
        let mut value = HeaderValue::from_str(&format!("Bearer {token}"))
            .map_err(|_| refusal("the token has characters that it cannot have".into()))?;
        value.set_sensitive(true);
        request.headers_mut().insert(AUTHORIZATION, value);
    }
    let limits = WebSocketConfig::default()
        .max_message_size(Some(MAX_FRAME))
        .max_frame_size(Some(MAX_FRAME));
    let connecting = connect_async_tls_with_config(request, Some(limits), true, Some(trust()));
    match timeout(CONNECT, connecting).await {
        Ok(Ok((socket, _))) => Ok(socket),
        Ok(Err(e)) => Err(Refusal {
            status: match &e {
                Error::Http(answer) => Some(answer.status().as_u16()),
                _ => None,
            },
            why: e.to_string(),
        }),
        Err(_) => Err(refusal("no answer".into())),
    }
}

/// One connection while it is served.
#[derive(Clone)]
pub(crate) struct Line {
    pub number: u64,
    frames: mpsc::WeakUnboundedSender<String>,
    hurry: Arc<Notify>,
}

impl Line {
    pub fn new(number: u64, frames: mpsc::WeakUnboundedSender<String>) -> Self {
        let hurry = Arc::default();
        Self {
            number,
            frames,
            hurry,
        }
    }

    /// It ends soon if the other side does not answer at once.
    pub fn check(&self) {
        if let Some(frames) = self.frames.upgrade() {
            let _ = frames.send(json!({"beat": true}).to_string());
            self.hurry.notify_one();
        }
    }
}

/// Carry the frames until the connection ends; says why it did. `other` gets the frames that are not of the
/// Host, and can end it.
pub(crate) async fn serve(
    shared: &Shared,
    socket: Socket,
    mut frames: mpsc::UnboundedReceiver<String>,
    line: &Line,
    mut other: impl FnMut(Value) -> Option<String>,
) -> String {
    let (mut sink, mut stream) = socket.split();
    let write = async {
        let mut beat = interval(BEAT);
        beat.set_missed_tick_behavior(MissedTickBehavior::Delay);
        loop {
            let frame = tokio::select! {
                _ = beat.tick() => json!({"beat": true}).to_string(),
                frame = frames.recv() => match frame {
                    Some(frame) => frame,
                    None => return "closed".into(),
                },
            };
            if let Err(e) = sink.send(Message::text(frame)).await {
                return e.to_string();
            }
        }
    };
    let read = async {
        let mut silence = SILENCE;
        loop {
            let next = tokio::select! {
                next = timeout(silence, stream.next()) => next,
                _ = line.hurry.notified() => {
                    silence = AT_ONCE;
                    continue;
                }
            };
            silence = SILENCE;
            match next {
                Err(_) => return "the Host is silent".into(),
                Ok(None | Some(Ok(Message::Close(_)))) => {
                    return "the Host ended the connection".into();
                }
                Ok(Some(Err(e))) => return e.to_string(),
                Ok(Some(Ok(Message::Text(text)))) => {
                    if let Some(why) = shared.received(line.number, &text).and_then(&mut other) {
                        return why;
                    }
                }
                Ok(Some(Ok(_))) => {}
            }
        }
    };
    tokio::select! { why = write => why, why = read => why }
}
