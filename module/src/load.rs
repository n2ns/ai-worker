//! Loads the modules of one program, each in a thread of its own, and closes and opens them.

use crate::{
    Call, Command, Context, Error, Event, Loader, Module, Page, Plugin,
    bridge::{self, Note, Remote},
    program::{Data, Services, Voice},
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    any::Any,
    panic::{AssertUnwindSafe, catch_unwind},
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicBool, Ordering},
        mpsc::{Receiver, RecvTimeoutError, Sender, channel},
    },
    thread,
    time::{Duration, Instant},
};

const TICK: Duration = Duration::from_secs(1);
/// Between the names of the module and the command. No name of a module has it.
const BETWEEN: &str = "__";

/// How long the program waits for modules.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    /// For the background of all modules together, because the user waits for the answer.
    pub background: Duration,
    /// For one command.
    pub call: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            background: Duration::from_millis(300),
            call: Duration::from_secs(20),
        }
    }
}

/// What a program loads its modules with.
pub struct Setup {
    /// All installed ones. Those of the other program are left to it.
    pub plugins: Vec<Plugin>,
    /// The names of those that the user has closed. The program keeps them.
    pub closed: Vec<String>,
    pub data: Arc<dyn Data>,
    pub services: Arc<dyn Services>,
    pub limits: Limits,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum State {
    Closed,
    Starting,
    Open,
    /// It could not start or has panicked. [`Modules::open`] tries again.
    Failed(String),
}

/// The modules of one program. They end when this is dropped.
pub struct Modules(Arc<Inner>);

pub(crate) struct Inner {
    pub parts: Arc<Parts>,
    pub limits: Limits,
    slots: Mutex<Slots>,
    pub notes: Sender<Note>,
    pub remote: Mutex<Remote>,
}

/// What the modules can use of the program.
pub(crate) struct Parts {
    pub data: Arc<dyn Data>,
    pub services: Arc<dyn Services>,
    /// Only the client has one.
    pub voice: Option<Arc<dyn Voice>>,
}

struct Slots {
    all: Vec<Slot>,
    connected: bool,
}

struct Slot {
    plugin: Plugin,
    /// None while it is closed.
    active: Option<Active>,
}

struct Active {
    jobs: Sender<Job>,
    run: Arc<Run>,
}

/// One start of a module. A thread that is stuck keeps its own and cannot disturb the next start.
pub(crate) struct Run {
    alive: AtomicBool,
    status: Mutex<Status>,
}

enum Status {
    Starting,
    Open(Offer),
    Failed(String),
}

/// What a module has for the user now.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub(crate) struct Offer {
    pub commands: Vec<Command>,
    pub background: Option<String>,
    pub list: Option<Page>,
}

pub(crate) enum Job {
    Event(Event),
    Background {
        words: String,
        until: Instant,
        reply: Sender<(usize, String)>,
        place: usize,
    },
    Call {
        call: Call,
        /// Nobody waits for the result after this, so it does not begin any more.
        until: Instant,
        reply: Reply,
    },
    Stop,
}

type Answer = Result<String, String>;

/// Takes one answer, and makes one up if the module ends without giving it.
pub(crate) struct Reply(Option<Box<dyn FnOnce(Answer) + Send>>);

impl Reply {
    /// `send` must not block.
    pub fn new(send: impl FnOnce(Answer) + Send + 'static) -> Self {
        Self(Some(Box::new(send)))
    }

    pub fn send(mut self, answer: Answer) {
        if let Some(send) = self.0.take() {
            send(answer);
        }
    }
}

impl Drop for Reply {
    fn drop(&mut self) {
        if let Some(send) = self.0.take() {
            send(Err("the module has ended without an answer".into()));
        }
    }
}

pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|error| error.into_inner())
}

impl Run {
    pub fn alive(&self) -> bool {
        self.alive.load(Ordering::Acquire)
    }

    fn end(&self) {
        self.alive.store(false, Ordering::Release);
    }

    fn fail(&self, error: String) {
        self.end();
        *lock(&self.status) = Status::Failed(error);
    }

    fn offer(&self) -> Option<Offer> {
        match &*lock(&self.status) {
            Status::Open(offer) if self.alive() => Some(offer.clone()),
            _ => None,
        }
    }
}

impl Modules {
    /// Load the modules of the client. It also has what those of the worker offer.
    pub fn client(setup: Setup, voice: Arc<dyn Voice>) -> Self {
        Self::load(setup, Loader::Client, Some(voice))
    }

    /// Load the modules of the worker, and offer them to the clients.
    pub fn worker(setup: Setup) -> Self {
        Self::load(setup, Loader::Worker, None)
    }

    fn load(setup: Setup, loader: Loader, voice: Option<Arc<dyn Voice>>) -> Self {
        let mut all: Vec<Slot> = Vec::new();
        for plugin in setup.plugins.into_iter().filter(|one| one.loader == loader) {
            if all.iter().any(|slot| slot.plugin.name == plugin.name) {
                log::error!(
                    "there are two modules {}; the second is left out",
                    plugin.name
                );
                continue;
            }
            all.push(Slot {
                plugin,
                active: None,
            });
        }
        let (notes, inbox) = channel();
        let inner = Arc::new(Inner {
            parts: Arc::new(Parts {
                data: setup.data,
                services: setup.services,
                voice,
            }),
            limits: setup.limits,
            slots: Mutex::new(Slots {
                all,
                connected: false,
            }),
            notes,
            remote: Mutex::default(),
        });
        bridge::start(inner.clone(), inbox);
        let modules = Self(inner);
        for (name, _) in modules.states() {
            if !setup.closed.iter().any(|closed| closed == name) {
                modules.open(name);
            }
        }
        modules
    }

    /// Start a module of this program that is closed or has failed. This does not wait until it runs.
    pub fn open(&self, name: &str) {
        let mut slots = lock(&self.0.slots);
        let connected = slots.connected;
        let Some(slot) = slots.all.iter_mut().find(|slot| slot.plugin.name == name) else {
            return;
        };
        if slot.active.as_ref().is_some_and(|one| one.run.alive()) {
            return;
        }
        slot.active = Some(launch(slot.plugin, &self.0, connected));
    }

    /// End a module of this program. This does not wait for what it is doing.
    pub fn close(&self, name: &str) {
        let mut slots = lock(&self.0.slots);
        if let Some(slot) = slots.all.iter_mut().find(|slot| slot.plugin.name == name)
            && let Some(active) = slot.active.take()
        {
            active.run.end();
            let _ = active.jobs.send(Job::Stop);
            let _ = self.0.notes.send(Note::Offers);
        }
    }

    /// How the modules of this program are.
    pub fn states(&self) -> Vec<(&'static str, State)> {
        let state = |slot: &Slot| match &slot.active {
            None => State::Closed,
            Some(active) => match &*lock(&active.run.status) {
                Status::Starting => State::Starting,
                Status::Open(_) => State::Open,
                Status::Failed(error) => State::Failed(error.clone()),
            },
        };
        let slots = lock(&self.0.slots);
        let all = slots.all.iter();
        all.map(|slot| (slot.plugin.name, state(slot))).collect()
    }

    /// Tell the modules of this program what has happened. [`Event::Data`] and [`Event::Tick`] come by
    /// themselves.
    pub fn tell(&self, event: Event) {
        let mut slots = lock(&self.0.slots);
        match event {
            Event::Connected => slots.connected = true,
            Event::Disconnected => slots.connected = false,
            _ => {}
        }
        for active in slots.all.iter().filter_map(|slot| slot.active.as_ref()) {
            let _ = active.jobs.send(Job::Event(event.clone()));
        }
    }

    /// What the modules have to say before the chat model answers these words, each with its name. Those that
    /// are too slow are left out. The words stay in this program.
    pub fn background(&self, words: &str) -> Vec<(String, String)> {
        let until = Instant::now() + self.0.limits.background;
        let (reply, replies) = channel();
        let mut asked = Vec::new();
        for slot in &lock(&self.0.slots).all {
            // One that has not started yet would only use up the time.
            if let Some(active) = &slot.active
                && active.run.offer().is_some()
            {
                let _ = active.jobs.send(Job::Background {
                    words: words.into(),
                    until,
                    reply: reply.clone(),
                    place: asked.len(),
                });
                asked.push(slot.plugin.name);
            }
        }
        drop(reply);
        let mut texts = Vec::new();
        while let Ok(text) = replies.recv_timeout(until.saturating_duration_since(Instant::now())) {
            texts.push(text);
        }
        texts.sort();
        let own = texts
            .into_iter()
            .map(|(place, text)| (asked[place].to_string(), text));
        let others = self.remote_offers();
        let others = others
            .into_iter()
            .filter_map(|(name, offer)| Some((name, offer.background?)));
        own.chain(others).collect()
    }

    /// All commands for the chat model, with the names that [`Modules::call`] takes.
    pub fn commands(&self) -> Vec<Command> {
        let full = |(module, offer): (String, Offer)| {
            offer.commands.into_iter().map(move |command| Command {
                name: format!("{module}{BETWEEN}{}", command.name),
                ..command
            })
        };
        self.offers().into_iter().flat_map(full).collect()
    }

    /// The command that the user means if these are all of his words, for [`Modules::call`] with the
    /// arguments `{}` and with the words in `said`. None if the chat model has to answer them.
    pub fn phrase(&self, words: &str) -> Option<String> {
        let mut commands = self.commands().into_iter();
        let found = commands.find(|command| command.is_meant_by(words));
        found.map(|command| command.name)
    }

    /// The pages of the modules, each with the name of the module. For a button, use [`Modules::call`] with
    /// what is in it and without anything in `said`.
    pub fn lists(&self) -> Vec<(String, Page)> {
        let page = |(module, offer): (String, Offer)| {
            let mut page = offer.list?;
            let rows = page.rows.iter_mut().flat_map(|row| &mut row.buttons);
            for button in rows.chain(&mut page.buttons) {
                button.command = format!("{module}{BETWEEN}{}", button.command);
            }
            Some((module, page))
        };
        self.offers().into_iter().filter_map(page).collect()
    }

    /// Carry out a command, wherever its module is, and return the text or the error for the chat model.
    /// `said` are the last texts of the user, the latest at the end.
    pub fn call(&self, name: &str, arguments: Value, said: &[String]) -> Result<String, String> {
        if !self.commands().iter().any(|command| command.name == name) {
            return Err(format!("there is no command {name} now"));
        }
        let (module, command) = name.split_once(BETWEEN).unwrap_or_default();
        let call = Call {
            command: command.into(),
            arguments,
            said: said.into(),
        };
        if !self.0.has(module) {
            return bridge::call(&self.0, module, call);
        }
        let (send, answer) = channel();
        let reply = Reply::new(move |answer| {
            let _ = send.send(answer);
        });
        self.0
            .run(module, call, Instant::now() + self.0.limits.call, reply);
        answer
            .recv_timeout(self.0.limits.call)
            .unwrap_or_else(|_| Err(late(module)))
    }

    /// The client has said this, see [`Voice::say`].
    pub fn spoken(&self, id: &str) {
        let _ = self.0.notes.send(Note::Spoken(id.into()));
    }

    /// What there is from the modules here and from those of the worker.
    fn offers(&self) -> Vec<(String, Offer)> {
        let mut offers = self.0.offers();
        offers.extend(self.remote_offers());
        offers
    }

    fn remote_offers(&self) -> Vec<(String, Offer)> {
        let remote = lock(&self.0.remote);
        let offers = remote.offers.iter();
        offers
            .filter(|(name, _)| !self.0.has(name))
            .map(|(name, offer)| (name.clone(), offer.clone()))
            .collect()
    }
}

impl Drop for Modules {
    fn drop(&mut self) {
        // The offers stay, because the worker comes back.
        let _ = self.0.notes.send(Note::Stop);
        for slot in &mut lock(&self.0.slots).all {
            if let Some(active) = slot.active.take() {
                active.run.end();
                let _ = active.jobs.send(Job::Stop);
            }
        }
    }
}

impl Inner {
    /// Whether this program loads the module, even if it is closed.
    fn has(&self, name: &str) -> bool {
        let slots = lock(&self.slots);
        slots.all.iter().any(|slot| slot.plugin.name == name)
    }

    /// What the modules here have now.
    pub fn offers(&self) -> Vec<(String, Offer)> {
        let slots = lock(&self.slots);
        let offer = |slot: &Slot| {
            let offer = slot.active.as_ref()?.run.offer()?;
            Some((slot.plugin.name.to_string(), offer))
        };
        slots.all.iter().filter_map(offer).collect()
    }

    /// Let a module here carry this out.
    pub fn run(&self, module: &str, call: Call, until: Instant, reply: Reply) {
        let slots = lock(&self.slots);
        let slot = slots.all.iter().find(|slot| slot.plugin.name == module);
        match slot.and_then(|slot| slot.active.as_ref()) {
            // If the module has ended, the reply says so.
            Some(active) => drop(active.jobs.send(Job::Call { call, until, reply })),
            None => reply.send(Err(format!("the module {module} is closed"))),
        }
    }
}

pub(crate) fn late(module: &str) -> String {
    format!("the module {module} has not answered in time, and may still carry it out")
}

fn launch(plugin: Plugin, inner: &Inner, connected: bool) -> Active {
    let (jobs, inbox) = channel();
    let run = Arc::new(Run {
        alive: AtomicBool::new(true),
        status: Mutex::new(Status::Starting),
    });
    if connected {
        let _ = jobs.send(Job::Event(Event::Connected));
    }
    let context = Context {
        name: plugin.name,
        parts: inner.parts.clone(),
        run: run.clone(),
        jobs: jobs.clone(),
    };
    let notes = inner.notes.clone();
    let body = move || {
        let run = context.run.clone();
        let result = catch_unwind(AssertUnwindSafe(|| live(plugin, context, &inbox, &notes)));
        let error = match result {
            Ok(Ok(())) => return,
            Ok(Err(error)) => error.to_string(),
            Err(panic) => format!("panicked: {}", text(&*panic)),
        };
        log::error!("the module {} has failed: {error}", plugin.name);
        run.fail(error);
        let _ = notes.send(Note::Offers);
    };
    let thread = thread::Builder::new().name(format!("module {}", plugin.name));
    if let Err(error) = thread.spawn(body) {
        run.fail(error.to_string());
    }
    Active { jobs, run }
}

fn text(panic: &(dyn Any + Send)) -> &str {
    let text = panic.downcast_ref::<String>().map(String::as_str);
    text.or(panic.downcast_ref::<&str>().copied())
        .unwrap_or("no reason given")
}

/// The whole life of a module.
fn live(
    plugin: Plugin,
    context: Context,
    jobs: &Receiver<Job>,
    notes: &Sender<Note>,
) -> Result<(), Error> {
    check(plugin.name)?;
    let run = context.run.clone();
    let offered = context.parts.voice.is_none();
    let mut module = (plugin.start)(context)?;
    let refresh = |module: &mut dyn Module| -> Result<(), Error> {
        let commands = module.commands();
        check_commands(plugin.name, &commands)?;
        let offer = Offer {
            commands,
            background: offered.then(|| module.background("")).flatten(),
            list: module.list(),
        };
        let mut status = lock(&run.status);
        if !matches!(&*status, Status::Open(old) if *old == offer) {
            *status = Status::Open(offer);
            let _ = notes.send(Note::Offers);
        }
        Ok(())
    };
    refresh(&mut *module)?;
    let mut tick = Instant::now() + TICK;
    while run.alive() {
        let mut answer = None;
        match jobs.recv_timeout(tick.saturating_duration_since(Instant::now())) {
            Ok(Job::Event(event)) => module.event(&event),
            Ok(Job::Background {
                words,
                until,
                reply,
                place,
            }) => {
                if Instant::now() < until
                    && let Some(text) = module.background(&words)
                {
                    let _ = reply.send((place, text));
                }
                continue;
            }
            Ok(Job::Call { call, until, reply }) => {
                if Instant::now() < until {
                    let result = module.call(&call).map_err(|error| error.to_string());
                    answer = Some((reply, result));
                }
            }
            Err(RecvTimeoutError::Timeout) => {
                tick = Instant::now() + TICK;
                module.event(&Event::Tick);
            }
            Ok(Job::Stop) | Err(RecvTimeoutError::Disconnected) => break,
        }
        refresh(&mut *module)?;
        // Whoever gets the answer already sees what it has changed.
        if let Some((reply, result)) = answer {
            reply.send(result);
        }
    }
    Ok(())
}

fn check(name: &str) -> Result<(), Error> {
    let fits = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-';
    if name.is_empty() || name.len() > 48 || !name.chars().all(fits) || name == bridge::MODULE {
        return Err(format!("{name:?} cannot be the name of a module").into());
    }
    Ok(())
}

fn check_commands(module: &str, commands: &[Command]) -> Result<(), Error> {
    let fits = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '-';
    for (index, Command { name, .. }) in commands.iter().enumerate() {
        if name.is_empty()
            || module.len() + BETWEEN.len() + name.len() > 64
            || !name.chars().all(fits)
            || commands[..index].iter().any(|other| other.name == *name)
        {
            return Err(
                format!("{name:?} cannot be the name of a command, or is there twice").into(),
            );
        }
    }
    Ok(())
}
