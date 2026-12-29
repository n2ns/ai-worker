//! Brings what the modules of the worker have to the clients, through the data of a reserved module in the
//! Host: `offer/<module>`, `call/<id>`, `answer/<id>` and `say/<id>`. Only workers write offers and only
//! clients read them. A call and its answer carry the time until which somebody waits, so whatever a program
//! has left behind is recognized by that.

use crate::{
    Call, Change, Error, Loader,
    load::{Inner, Offer, Parts, Reply, late, lock},
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    process,
    sync::{
        Arc, LazyLock,
        atomic::{AtomicU64, Ordering},
        mpsc::{Receiver, Sender, channel},
    },
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

/// The reserved name.
pub(crate) const MODULE: &str = "modules";

/// What the thread of the bridge does, one after the other.
pub(crate) enum Note {
    Change(Change),
    /// The modules here have something else to offer.
    Offers,
    Answer(String, Answered),
    Spoken(String),
    Stop,
}

/// What a client knows of the worker.
#[derive(Default)]
pub(crate) struct Remote {
    pub offers: BTreeMap<String, Offer>,
    waiting: HashMap<String, Waiting>,
}

struct Waiting {
    reply: Sender<Result<String, String>>,
    /// A worker has begun with it.
    taken: bool,
}

#[derive(Serialize, Deserialize)]
struct Asked {
    module: String,
    #[serde(flatten)]
    call: Call,
    /// In milliseconds since 1970.
    until: u64,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct Answered {
    result: Result<String, String>,
    /// That of the call.
    until: u64,
}

#[derive(Serialize, Deserialize)]
struct Said {
    module: String,
    text: String,
}

fn now() -> u64 {
    let time = SystemTime::now().duration_since(UNIX_EPOCH);
    time.unwrap_or_default().as_millis() as u64
}

/// What the IDs from this program begin with. No other start of a program has the same.
static ME: LazyLock<String> = LazyLock::new(|| {
    let time = SystemTime::now().duration_since(UNIX_EPOCH);
    let nanos = time.unwrap_or_default().as_nanos();
    format!("{nanos:x}-{:x}-", process::id())
});

fn new_id() -> String {
    static COUNT: AtomicU64 = AtomicU64::new(0);
    // With zeros, so that the keys are in the order of time.
    format!("{}{:08x}", *ME, COUNT.fetch_add(1, Ordering::Relaxed))
}

pub(crate) fn say(parts: &Parts, module: &str, text: &str) -> Result<String, Error> {
    let id = new_id();
    if let Some(voice) = &parts.voice {
        voice.say(&id, module, text);
        return Ok(id);
    }
    let said = json!(Said {
        module: module.into(),
        text: text.into(),
    });
    parts.data.put(MODULE, &format!("say/{id}"), said)?;
    Ok(id)
}

pub(crate) fn unsay(parts: &Parts, id: &str) -> Result<(), Error> {
    if let Some(voice) = &parts.voice {
        voice.hush(id);
        return Ok(());
    }
    // The clients see that it is gone.
    parts.data.delete(MODULE, &format!("say/{id}"))
}

/// Let the worker carry this out.
pub(crate) fn call(inner: &Inner, module: &str, call: Call) -> Result<String, String> {
    let end = Instant::now() + inner.limits.call;
    let id = new_id();
    let key = format!("call/{id}");
    let (reply, answer) = channel();
    let taken = false;
    lock(&inner.remote)
        .waiting
        .insert(id.clone(), Waiting { reply, taken });
    let asked = json!(Asked {
        module: module.into(),
        call,
        until: now() + inner.limits.call.as_millis() as u64,
    });
    if let Err(error) = inner.parts.data.put(MODULE, &key, asked) {
        lock(&inner.remote).waiting.remove(&id);
        return Err(format!("the module {module} cannot be reached: {error}"));
    }
    if let Ok(answer) = answer.recv_timeout(end.saturating_duration_since(Instant::now())) {
        return answer;
    }
    let waiting = lock(&inner.remote).waiting.remove(&id);
    if waiting.is_some_and(|waiting| waiting.taken) {
        return Err(late(module));
    }
    // If this fails, the time in the call keeps it from being carried out.
    let _ = inner.parts.data.delete(MODULE, &key);
    Err(format!(
        "the program that has the module {module} does not respond, so nothing was done"
    ))
}

pub(crate) fn start(inner: Arc<Inner>, inbox: Receiver<Note>) {
    let notes = inner.notes.clone();
    let tell = move |change| notes.send(Note::Change(change)).is_ok();
    inner.parts.data.watch(MODULE, "", Box::new(tell));
    let loader = match inner.parts.voice {
        Some(_) => Loader::Client,
        None => Loader::Worker,
    };
    let body = move || match loader {
        Loader::Client => Client {
            inner,
            saying: HashSet::new(),
            spoken: HashSet::new(),
        }
        .run(inbox),
        Loader::Worker => Worker {
            inner,
            published: None,
            taken: HashMap::new(),
        }
        .run(inbox),
    };
    let thread = thread::Builder::new().name("modules".into());
    if let Err(error) = thread.spawn(body) {
        log::error!("the modules cannot reach the other programs: {error}");
    }
}

fn read<T: DeserializeOwned>(key: &str, value: Value) -> Option<T> {
    let read = serde_json::from_value(value);
    read.inspect_err(|_| log::warn!("{key} is not as expected"))
        .ok()
}

/// Whether nothing is there afterwards.
fn delete(inner: &Inner, key: &str) -> bool {
    let done = inner.parts.data.delete(MODULE, key);
    done.inspect_err(|error| log::warn!("cannot delete {key}: {error}"))
        .is_ok()
}

struct Client {
    inner: Arc<Inner>,
    /// What the voice has got from the worker and not said yet.
    saying: HashSet<String>,
    /// What it has said, until it is gone from the Host.
    spoken: HashSet<String>,
}

impl Client {
    fn run(mut self, inbox: Receiver<Note>) {
        for note in inbox {
            match note {
                Note::Change(Change::All(items)) => self.all(items),
                Note::Change(Change::Put { key, value }) => self.put(&key, value),
                Note::Change(Change::Deleted { key }) => self.deleted(&key),
                Note::Spoken(id) => {
                    if self.saying.remove(&id) {
                        delete(&self.inner, &format!("say/{id}"));
                        self.spoken.insert(id);
                    }
                }
                Note::Offers | Note::Answer(..) => {}
                Note::Stop => return,
            }
        }
    }

    fn all(&mut self, items: Vec<(String, Value)>) {
        let there: HashSet<&str> = items.iter().map(|(key, _)| key.as_str()).collect();
        let gone = |id: &String| !there.contains(format!("say/{id}").as_str());
        self.spoken.retain(|id| !gone(id));
        for id in self.saying.extract_if(|id| gone(id)) {
            hush(&self.inner, &id);
        }
        let offer = |(key, value): &(String, Value)| {
            let module = key.strip_prefix("offer/")?;
            Some((module.into(), read(key, value.clone()).unwrap_or_default()))
        };
        let offers = items.iter().filter_map(offer).collect();
        {
            // At once, so that nobody finds a command missing in between.
            let mut remote = lock(&self.inner.remote);
            remote.offers = offers;
            for (id, waiting) in &mut remote.waiting {
                waiting.taken |= !there.contains(format!("call/{id}").as_str());
            }
        }
        for (key, value) in items {
            if key.starts_with("offer/") {
                continue;
            }
            self.put(&key, value);
        }
    }

    fn put(&mut self, key: &str, value: Value) {
        match key.split_once('/') {
            Some(("offer", module)) => {
                let offer = read(key, value).unwrap_or_default();
                let mut remote = lock(&self.inner.remote);
                remote.offers.insert(module.into(), offer);
            }
            Some(("answer", id)) => {
                let waiting = lock(&self.inner.remote).waiting.remove(id);
                let mine = waiting.is_some() || id.starts_with(ME.as_str());
                let answered = read::<Answered>(key, value);
                // Another client may still wait for this one.
                if mine || answered.as_ref().is_none_or(|one| one.until < now()) {
                    delete(&self.inner, key);
                }
                if let (Some(waiting), Some(answered)) = (waiting, answered) {
                    let _ = waiting.reply.send(answered.result);
                }
            }
            Some(("say", id)) => {
                if self.spoken.contains(id) {
                    delete(&self.inner, key);
                } else if !self.saying.contains(id)
                    && let Some(said) = read::<Said>(key, value)
                    && let Some(voice) = &self.inner.parts.voice
                {
                    self.saying.insert(id.into());
                    voice.say(id, &said.module, &said.text);
                }
            }
            _ => {}
        }
    }

    fn deleted(&mut self, key: &str) {
        match key.split_once('/') {
            Some(("offer", module)) => {
                lock(&self.inner.remote).offers.remove(module);
            }
            Some(("call", id)) => {
                if let Some(waiting) = lock(&self.inner.remote).waiting.get_mut(id) {
                    waiting.taken = true;
                }
            }
            Some(("say", id)) => {
                self.spoken.remove(id);
                if self.saying.remove(id) {
                    hush(&self.inner, id);
                }
            }
            _ => {}
        }
    }
}

fn hush(inner: &Inner, id: &str) {
    if let Some(voice) = &inner.parts.voice {
        voice.hush(id);
    }
}

struct Worker {
    inner: Arc<Inner>,
    /// The offers in the Host. None until they are known.
    published: Option<BTreeMap<String, Value>>,
    /// The calls that were begun, until nobody waits for them, because they can come once more with
    /// everything after a new connection.
    taken: HashMap<String, u64>,
}

impl Worker {
    fn run(mut self, inbox: Receiver<Note>) {
        for note in inbox {
            match note {
                Note::Change(Change::All(items)) => self.all(items),
                Note::Change(Change::Put { key, value }) => {
                    if let Some(id) = key.strip_prefix("call/") {
                        self.take(id, &key, value);
                    }
                }
                Note::Offers => self.publish(),
                Note::Answer(id, answered) => {
                    let key = format!("answer/{id}");
                    if let Err(error) = self.inner.parts.data.put(MODULE, &key, json!(answered)) {
                        log::warn!("cannot answer a call: {error}");
                    }
                }
                Note::Change(Change::Deleted { .. }) | Note::Spoken(_) => {}
                Note::Stop => return,
            }
        }
    }

    fn all(&mut self, items: Vec<(String, Value)>) {
        let mut offers = BTreeMap::new();
        let mut calls = Vec::new();
        for (key, value) in items {
            if let Some(module) = key.strip_prefix("offer/") {
                offers.insert(module.to_string(), value);
            } else if key.starts_with("call/") {
                calls.push((key, value));
            }
        }
        self.published = Some(offers);
        self.publish();
        for (key, value) in calls {
            self.take(&key["call/".len()..], &key, value);
        }
    }

    /// Make the offers in the Host those of the modules that run here. This also deletes those of modules that
    /// are closed or not installed any more.
    fn publish(&mut self) {
        let Some(published) = &mut self.published else {
            return;
        };
        let offers = self.inner.offers().into_iter();
        let offers: BTreeMap<_, _> = offers.map(|(name, offer)| (name, json!(offer))).collect();
        published.retain(|name, _| {
            offers.contains_key(name) || !delete(&self.inner, &format!("offer/{name}"))
        });
        for (name, offer) in offers {
            if published.get(&name) == Some(&offer) {
                continue;
            }
            let key = format!("offer/{name}");
            match self.inner.parts.data.put(MODULE, &key, offer.clone()) {
                Ok(()) => drop(published.insert(name, offer)),
                Err(error) => log::warn!("cannot offer the module {name}: {error}"),
            }
        }
    }

    /// Carry out a call, unless it was already begun or nobody waits for it any more.
    fn take(&mut self, id: &str, key: &str, value: Value) {
        let now = now();
        self.taken.retain(|_, until| *until > now);
        // While the deletion fails, the call stays and comes again with the next connection.
        if !delete(&self.inner, key) || self.taken.contains_key(id) {
            return;
        }
        let Some(asked) = read::<Asked>(key, value).filter(|asked| asked.until > now) else {
            return;
        };
        let until = asked.until;
        self.taken.insert(id.into(), until);
        let (notes, id) = (self.inner.notes.clone(), id.to_string());
        let reply = Reply::new(move |result| {
            let _ = notes.send(Note::Answer(id, Answered { result, until }));
        });
        let end = Instant::now() + Duration::from_millis(until - now);
        self.inner.run(&asked.module, asked.call, end, reply);
    }
}
