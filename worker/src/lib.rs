//! Does the tasks and loads the modules that go on without the client.

mod contact;
mod file;
mod helpers;
mod letters;
mod own_rules;
mod services;
mod tasks;
mod work;

pub use helpers::Helpers;
pub use work::Work;

use nexus_core::{CHAT, SPEECH};
use nexus_link::{Config, Link, LinkError, LinkState, SessionEvent, SessionInfo};
use nexus_module::{Event, Limits, Modules, Setup};
use nexus_module_data::HostData;
use services::FromHost;
use std::{
    fs,
    path::{Path, absolute},
    process,
    sync::{
        Arc,
        mpsc::{Receiver, RecvTimeoutError, Sender, channel},
    },
    thread,
    time::{Duration, Instant},
};
use tasks::Tasks;

/// Between two looks at whether the present task is still wanted, and before a request is tried again.
const AGAIN: Duration = Duration::from_secs(2);
/// For the end. A Host that does not answer, or a program that a task has started, must not hold this one
/// longer.
const END: Duration = Duration::from_secs(12);
/// How long the present work may take to stop then.
const STOP: Duration = Duration::from_secs(2);

enum Happened {
    Link(LinkState),
    Session(SessionEvent),
    /// The present work asks this, or goes on.
    Asks(Option<String>),
    /// A safe description of a tool step, distinct from a question or a final result.
    Progress(String),
    /// It has taken what other sessions have written.
    Heard,
    /// The present work has ended.
    Done(Result<String, String>),
    /// The supervisor has a replacement ready. Finish this task first.
    Update,
    /// The program is asked to end.
    End,
}

struct Log;

impl log::Log for Log {
    /// Never what is in the tasks. Other libraries only have a say when something is wrong. The one for the
    /// tools of the user has none, because its warnings hold whole addresses, and some of these have a key.
    fn enabled(&self, about: &log::Metadata) -> bool {
        let target = about.target();
        if [SPEECH, CHAT].contains(&target) || target.starts_with("rmcp") {
            return false;
        }
        let ours = target.starts_with("nexus_");
        about.level()
            <= if ours {
                log::Level::Info
            } else {
                log::Level::Warn
            }
    }

    fn log(&self, record: &log::Record) {
        if self.enabled(record.metadata()) {
            let time = chrono::Local::now().format("%F %T");
            eprintln!("{time} {} {}", record.level(), record.args());
        }
    }

    fn flush(&self) {}
}

/// Begin to write the log to the standard error.
pub fn start_log() {
    log::set_logger(&Log).expect("the only logger");
    log::set_max_level(log::LevelFilter::Info);
}

/// Who the worker is at the Host.
const CLIENT: &str = "mr-six";
const ID: &str = "worker";
/// How long the uninstaller has to wait for a Host that is not there.
const LEAVE: Duration = Duration::from_secs(5);

/// Tell the Host that the worker is being uninstalled, so that nobody hands out tasks to it any more.
pub fn leave(host: &str) -> Result<(), LinkError> {
    nexus_link::leave(host, CLIENT, ID, LEAVE)
}

/// Until the system asks the program to end. `root` is for its own state.
pub fn run(
    host: String,
    root: &Path,
    work: impl FnOnce(&Path) -> Result<Arc<dyn Work>, String>,
) -> Result<(), String> {
    run_inner(host, root, work, None).map(|_| ())
}

/// The supervisor keeps the scheduled process alive through a change of version.
/// Only an explicit request, followed by a successful drain, permits a replacement.
pub fn supervised(
    host: String,
    root: &Path,
    work: impl FnOnce(&Path) -> Result<Arc<dyn Work>, String>,
    version: &str,
) -> Result<bool, String> {
    run_inner(host, root, work, Some(version))
}

fn run_inner(
    host: String,
    root: &Path,
    work: impl FnOnce(&Path) -> Result<Arc<dyn Work>, String>,
    version: Option<&str>,
) -> Result<bool, String> {
    let failed = |error| format!("{}: {error}", root.display());
    let root = absolute(root).map_err(failed)?;
    fs::create_dir_all(&root).map_err(failed)?;
    let closed = services::closed(&root)?;

    let (happened, inbox) = channel();
    let end = happened.clone();
    ctrlc::set_handler(move || {
        let _ = end.send(Happened::End);
        thread::sleep(END);
        log::warn!("it takes too long to end");
        process::exit(1);
    })
    .map_err(|error| format!("cannot wait for signals: {error}"))?;

    if version.is_some() {
        let signal = happened.clone();
        thread::spawn(move || {
            use std::io::Read;
            let mut input = std::io::stdin().lock();
            let mut command = [0];
            if input.read_exact(&mut command).is_ok() && command == [1] {
                let _ = signal.send(Happened::Update);
                let _ = input.read_exact(&mut command);
            }
            // Also on a lost supervisor. Never leave an orphan working.
            let _ = signal.send(Happened::End);
        });
    }

    let config = Config::new(host.clone(), root.join("link.json"));
    let (link, states) = Link::start(config).map_err(|error| error.to_string())?;
    let link = Arc::new(link);
    let (session, events) = link.session(SessionInfo {
        client: CLIENT.into(),
        id: ID.into(),
        cwd: String::new(),
        title: "AI Worker".into(),
    });
    forward(states, &happened, Happened::Link);
    forward(events, &happened, Happened::Session);

    let session = Arc::new(session);
    let work = work(&root)?;
    let services = Arc::new(FromHost::new(&session, work.clone()));
    let modules = Modules::worker(Setup {
        plugins: nexus_modules_installed::all(),
        closed,
        data: Arc::new(HostData(link.clone())),
        services: services.clone(),
        limits: Limits::default(),
    });
    let mut tasks = Tasks::new(
        session.clone(),
        services,
        modules,
        work.clone(),
        root,
        happened,
    )?;
    if let Some(version) = version {
        // Local startup is complete. The Host can be temporarily offline.
        println!("ready {version}");
    }
    let ended = serve(&host, &inbox, &mut tasks);

    if tasks.stop() {
        let begin = Instant::now();
        while let Ok(event) = inbox.recv_timeout(STOP.saturating_sub(begin.elapsed())) {
            if matches!(event, Happened::Done(_)) {
                break;
            }
        }
    }
    work.end();
    // The modules first, because they use the session.
    drop(tasks);
    if let Some(session) = Arc::into_inner(session) {
        match session.end() {
            Ok(()) => log::info!("the session has ended"),
            Err(error) => log::warn!("the session ends without the Host: {error}"),
        }
    }
    ended
}

fn forward<T: Send + 'static>(from: Receiver<T>, to: &Sender<Happened>, wrap: fn(T) -> Happened) {
    let to = to.clone();
    thread::spawn(move || from.into_iter().all(|event| to.send(wrap(event)).is_ok()));
}

/// Until the program is asked to end.
fn serve(host: &str, inbox: &Receiver<Happened>, tasks: &mut Tasks) -> Result<bool, String> {
    let mut updating = false;
    loop {
        match inbox.recv_timeout(AGAIN) {
            Ok(Happened::Link(LinkState::Connected)) => {
                log::info!("connected to the Host at {host}");
                tasks.modules.tell(Event::Connected);
            }
            Ok(Happened::Link(LinkState::Disconnected { why })) => {
                log::warn!("cannot reach the Host at {host}, trying again: {why}");
                tasks.registered = false;
                tasks.modules.tell(Event::Disconnected);
            }
            Ok(Happened::Session(SessionEvent::Registered { .. })) => {
                log::info!("the session is online");
                tasks.registered();
            }
            Ok(Happened::Session(SessionEvent::Refused(why))) => {
                log::error!("the Host does not take the session, trying again: {why}");
            }
            Ok(Happened::Session(SessionEvent::Wake(wake))) => tasks.woken(&wake),
            Ok(Happened::Session(SessionEvent::Offline)) => {
                return Err("the session was ended at the Host".into());
            }
            Ok(Happened::Asks(question)) => tasks.asks(question),
            Ok(Happened::Progress(text)) => tasks.progress(text),
            Ok(Happened::Heard) => tasks.heard(),
            Ok(Happened::Done(result)) => tasks.done(result),
            Ok(Happened::Update) => updating = true,
            Ok(Happened::End) | Err(RecvTimeoutError::Disconnected) => return Ok(false),
            Err(RecvTimeoutError::Timeout) => {}
        }
        match tasks.go(updating) {
            Ok(true) => return Ok(true),
            // The link tells about the connection itself.
            Ok(false) | Err(LinkError::NotConnected | LinkError::Lost) => {}
            Err(error) => log::warn!("trying again: {error}"),
        }
    }
}
