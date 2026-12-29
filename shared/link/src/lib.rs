//! The link of a Rust program to the Host (`GET /api/link`, contract/errors.json).
//!
//! The interface is synchronous and meant for ordinary threads; inside a tokio runtime its
//! calls panic. One [`Link`] carries any number of sessions and connects again by itself.

mod connection;
mod find;
mod handled;
mod leave;
mod roam;
mod session;

pub use find::{DISCOVERY_PORT, find};
pub use leave::leave;
pub use roam::{Nowhere, Reach, Relay, Roam, Roaming};
pub use session::{Session, SessionEvent, SessionInfo, Wake};

use connection::{Shared, answer};
use futures_util::future::join_all;
use handled::Handled;
use roam::Relays;
use serde_json::{Value, json};
use std::{
    fmt,
    path::PathBuf,
    sync::{Arc, Mutex, mpsc},
    time::Duration,
};
use tokio::{runtime::Runtime, sync::Notify};

pub struct Config {
    /// `host:port` of the Host.
    pub address: String,
    /// Remembers which messages were handled, also after the program starts again.
    /// Every program needs a file of its own, in a directory that exists.
    pub state_file: PathBuf,
    /// The pause before connecting again: it doubles from the first to the second.
    pub reconnect_min: Duration,
    pub reconnect_max: Duration,
}

impl Config {
    pub fn new(address: impl Into<String>, state_file: impl Into<PathBuf>) -> Self {
        Self {
            address: address.into(),
            state_file: state_file.into(),
            reconnect_min: Duration::from_secs(1),
            reconnect_max: Duration::from_secs(30),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LinkError {
    /// The Host is not reachable now: it was not asked.
    NotConnected,
    /// The connection ended before the answer: whether the Host did it is unknown.
    Lost,
    /// The Host answered with an error.
    Refused { status: u16, error: String },
    /// The request is above the 16 MiB of one frame.
    TooLarge,
    /// The session or the link has ended.
    Ended,
    /// The state file or the runtime failed.
    Local(String),
}

impl fmt::Display for LinkError {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            Self::NotConnected => f.write_str("the Host is not reachable"),
            Self::Lost => f.write_str(
                "the connection to the Host ended before its answer: whether it was done is unknown",
            ),
            Self::Refused { status, error } => write!(f, "the Host refused ({status}): {error}"),
            Self::TooLarge => f.write_str("the request is above 16 MiB"),
            Self::Ended => f.write_str("the session or the link has ended"),
            Self::Local(why) => f.write_str(why),
        }
    }
}

impl std::error::Error for LinkError {}

/// A change of the connection. The first failure to connect is told as well.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LinkState {
    Connected,
    Disconnected { why: String },
}

/// What a watch of module data tells, in order.
#[derive(Clone, Debug, PartialEq)]
pub enum WatchEvent {
    /// Everything there is under the prefix, by key: at the start and after every reconnection.
    /// It replaces all that was told before.
    All(Vec<(String, Value)>),
    Put {
        key: String,
        value: Value,
    },
    Deleted {
        key: String,
    },
    /// The Host refused the watch; it is asked again after the next reconnection.
    Refused(String),
}

/// The connection of this program to the Host. Dropping it disconnects without ending the
/// sessions, which then have a minute to come back.
pub struct Link {
    shared: Arc<Shared>,
    runtime: Option<Runtime>,
    /// Look for a better way.
    again: Arc<Notify>,
    /// Those to try, for a program that moves.
    relays: Arc<Mutex<Relays>>,
}

/// What each relay says, by its address.
pub type TakenBack = Vec<(String, Result<(), LinkError>)>;

impl Link {
    /// Start to connect, and keep trying.
    pub fn start(config: Config) -> Result<(Self, mpsc::Receiver<LinkState>), LinkError> {
        let (link, runtime) = Self::new(config.state_file.clone())?;
        let (states, changes) = mpsc::channel();
        runtime.spawn(connection::run(link.shared.clone(), config, states));
        Ok((link.with(runtime), changes))
    }

    /// As [`Link::start`], for a program that is not always in the network of the Host. `state_file` is that
    /// of [`Config`].
    pub fn roam(
        state_file: impl Into<PathBuf>,
        roam: Roam,
    ) -> Result<(Self, mpsc::Receiver<Roaming>), LinkError> {
        let (link, runtime) = Self::new(state_file.into())?;
        let (tell, news) = mpsc::channel();
        let (again, relays) = (link.again.clone(), link.relays.clone());
        relays.lock().unwrap().all.clone_from(&roam.relays);
        runtime.spawn(roam::run(link.shared.clone(), roam, relays, tell, again));
        Ok((link.with(runtime), news))
    }

    fn with(mut self, runtime: Runtime) -> Self {
        self.runtime = Some(runtime);
        self
    }

    fn new(state_file: PathBuf) -> Result<(Self, Runtime), LinkError> {
        let shared = Arc::new(Shared::new(Handled::open(state_file)?));
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .thread_name("nexus-link")
            .enable_all()
            .build()
            .map_err(|e| LinkError::Local(format!("cannot start the link: {e}")))?;
        let link = Self {
            shared,
            runtime: None,
            again: Arc::default(),
            relays: Arc::default(),
        };
        Ok((link, runtime))
    }

    /// The program is in front again, or knows of another change: check the connection, and look for a better
    /// way. Changes of the network are noticed without this.
    pub fn look_again(&self) {
        self.again.notify_one();
    }

    /// The addresses of the relays of the Host, in the order to try them. An older Host refuses with 400.
    pub fn relays(&self) -> Result<Vec<String>, LinkError> {
        let mut body = answer(self.shared.ask("relays", true.into())?.blocking_recv())?;
        let relays = serde_json::from_value(body["relays"].take());
        relays.map_err(|error| LinkError::Local(format!("no list of relays: {error}")))
    }

    /// Try these from now on. The present connection goes on.
    pub fn use_relays(&self, relays: Vec<Relay>) {
        *self.relays.lock().unwrap() = Relays {
            all: relays,
            ..Relays::default()
        };
    }

    /// The answer to a call that was left at this relay is noted here, and need not come again.
    pub fn seen(&self, relay: &str, request: &str) -> Result<(), LinkError> {
        self.shared.tell_relay(relay, json!({"seen": request}))
    }

    /// Take back a call at all the relays where it was left, also those without a connection. Their answers
    /// come together, each with the address. A relay refuses with 409 when the Host has got the call already,
    /// and with 404 when there is none.
    pub fn take_back(&self, request: &str, relays: Vec<Relay>) -> mpsc::Receiver<TakenBack> {
        let (sender, answers) = mpsc::channel();
        let runtime = self.runtime.as_ref().expect("taken only by drop");
        let (shared, request) = (self.shared.clone(), request.to_owned());
        runtime.spawn(async move {
            let ask = async |relay: &Relay| {
                let asked = shared.ask_relay(relay.url(), "drop", request.as_str().into());
                let got = match asked {
                    Ok(asked) => answer(asked.await),
                    Err(_) => {
                        let got = roam::drop_at(relay, &request).await;
                        got.and_then(|it| answer(Ok(it)))
                    }
                };
                (relay.url().to_owned(), got.map(drop))
            };
            let _ = sender.send(join_all(relays.iter().map(ask)).await);
        });
        answers
    }

    pub fn connected(&self) -> bool {
        *self.shared.epoch.borrow() != 0
    }

    /// Add a session, connected or not. It is registered as soon as the Host is there, and again
    /// after every reconnection.
    pub fn session(&self, info: SessionInfo) -> (Session, mpsc::Receiver<SessionEvent>) {
        let runtime = self.runtime.as_ref().expect("taken only by drop");
        Session::start(self.shared.clone(), runtime, info)
    }

    fn data(
        &self,
        op: &str,
        module: &str,
        key: &str,
        value: Option<Value>,
    ) -> Result<Value, LinkError> {
        let mut data = json!({"module": module, "op": op, "key": key});
        if let Some(value) = value {
            data["value"] = value;
        }
        answer(self.shared.ask("data", data)?.blocking_recv())
    }

    pub fn get(&self, module: &str, key: &str) -> Result<Option<Value>, LinkError> {
        let mut body = self.data("get", module, key, None)?;
        Ok((body["found"] == true).then(|| body["value"].take()))
    }

    pub fn put(&self, module: &str, key: &str, value: Value) -> Result<(), LinkError> {
        self.data("put", module, key, Some(value)).map(|_| ())
    }

    pub fn delete(&self, module: &str, key: &str) -> Result<(), LinkError> {
        self.data("delete", module, key, None).map(|_| ())
    }

    /// The values whose keys begin with `prefix`, by key.
    pub fn list(&self, module: &str, prefix: &str) -> Result<Vec<(String, Value)>, LinkError> {
        self.data("list", module, prefix, None)
            .map(connection::items)
    }

    /// Follow the values whose keys begin with `prefix`, this program's own changes included.
    /// Drop the receiver to stop.
    pub fn watch(&self, module: &str, prefix: &str) -> mpsc::Receiver<WatchEvent> {
        self.shared.watch(module, prefix)
    }
}

impl Drop for Link {
    fn drop(&mut self) {
        self.shared.close();
        if let Some(runtime) = self.runtime.take() {
            runtime.shutdown_background();
        }
    }
}
