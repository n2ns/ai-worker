//! Stands in for the Host and the program, to test modules without them.

use crate::{
    Change, Error, Limits, Modules, Plugin, Setup,
    program::{Data, Services, Tell, Voice},
};
use serde_json::Value;
use std::{
    collections::BTreeMap,
    env, fs,
    path::PathBuf,
    process,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

/// The data of the Host, in memory. Several programs can share it.
#[derive(Default)]
pub struct FakeHost(Mutex<Stored>);

#[derive(Default)]
struct Stored {
    away: bool,
    values: BTreeMap<(String, String), Value>,
    watches: Vec<(String, String, Tell)>,
}

impl Stored {
    fn there(&self) -> Result<(), Error> {
        if self.away {
            return Err("the Host is not there".into());
        }
        Ok(())
    }

    fn list(&self, module: &str, prefix: &str) -> Vec<(String, Value)> {
        let all = self.values.iter();
        all.filter(|((name, key), _)| name == module && key.starts_with(prefix))
            .map(|((_, key), value)| (key.clone(), value.clone()))
            .collect()
    }

    fn tell(&mut self, module: &str, key: &str, change: Change) {
        self.watches.retain_mut(|(name, prefix, tell)| {
            name != module || !key.starts_with(&*prefix) || tell(change.clone())
        });
    }
}

impl FakeHost {
    /// Cut all connections.
    pub fn leave(&self) {
        self.0.lock().unwrap().away = true;
    }

    /// Connect again, or connect once more, which tells everything again.
    pub fn come(&self) {
        let mut stored = self.0.lock().unwrap();
        stored.away = false;
        let mut watches = std::mem::take(&mut stored.watches);
        watches.retain_mut(|(name, prefix, tell)| tell(Change::All(stored.list(name, prefix))));
        stored.watches = watches;
    }
}

impl Data for FakeHost {
    fn get(&self, module: &str, key: &str) -> Result<Option<Value>, Error> {
        let stored = self.0.lock().unwrap();
        stored.there()?;
        Ok(stored.values.get(&(module.into(), key.into())).cloned())
    }

    fn put(&self, module: &str, key: &str, value: Value) -> Result<(), Error> {
        let mut stored = self.0.lock().unwrap();
        stored.there()?;
        let place = (module.into(), key.into());
        stored.values.insert(place, value.clone());
        let key = key.to_string();
        stored.tell(module, &key.clone(), Change::Put { key, value });
        Ok(())
    }

    fn delete(&self, module: &str, key: &str) -> Result<(), Error> {
        let mut stored = self.0.lock().unwrap();
        stored.there()?;
        if stored.values.remove(&(module.into(), key.into())).is_some() {
            stored.tell(module, key, Change::Deleted { key: key.into() });
        }
        Ok(())
    }

    fn list(&self, module: &str, prefix: &str) -> Result<Vec<(String, Value)>, Error> {
        let stored = self.0.lock().unwrap();
        stored.there()?;
        Ok(stored.list(module, prefix))
    }

    fn watch(&self, module: &str, prefix: &str, mut tell: Tell) {
        let mut stored = self.0.lock().unwrap();
        if stored.away || tell(Change::All(stored.list(module, prefix))) {
            stored.watches.push((module.into(), prefix.into(), tell));
        }
    }
}

/// The connection of one program to the [`FakeHost`], to cut it while the others keep theirs.
pub struct FakeLine {
    host: Arc<FakeHost>,
    state: Arc<Mutex<Line>>,
}

#[derive(Default)]
struct Line {
    away: bool,
    watches: Vec<(String, String, Tell)>,
}

impl FakeLine {
    pub fn new(host: &Arc<FakeHost>) -> Self {
        Self {
            host: host.clone(),
            state: Arc::default(),
        }
    }

    pub fn leave(&self) {
        self.state.lock().unwrap().away = true;
    }

    /// Connect again, which tells everything again.
    pub fn come(&self) {
        // The Host first, as when it tells of a change, so that none comes in between.
        let stored = self.host.0.lock().unwrap();
        let mut line = self.state.lock().unwrap();
        line.away = false;
        for (module, prefix, tell) in &mut line.watches {
            // Whoever wants no more ends with the next change.
            tell(Change::All(stored.list(module, prefix)));
        }
    }

    fn there(&self) -> Result<&FakeHost, Error> {
        if self.state.lock().unwrap().away {
            return Err("the Host is not there".into());
        }
        Ok(&self.host)
    }
}

impl Data for FakeLine {
    fn get(&self, module: &str, key: &str) -> Result<Option<Value>, Error> {
        self.there()?.get(module, key)
    }

    fn put(&self, module: &str, key: &str, value: Value) -> Result<(), Error> {
        self.there()?.put(module, key, value)
    }

    fn delete(&self, module: &str, key: &str) -> Result<(), Error> {
        self.there()?.delete(module, key)
    }

    fn list(&self, module: &str, prefix: &str) -> Result<Vec<(String, Value)>, Error> {
        self.there()?.list(module, prefix)
    }

    fn watch(&self, module: &str, prefix: &str, tell: Tell) {
        let place = {
            let mut line = self.state.lock().unwrap();
            line.watches.push((module.into(), prefix.into(), tell));
            line.watches.len() - 1
        };
        let state = self.state.clone();
        let forward = move |change| {
            let mut line = state.lock().unwrap();
            line.away || (line.watches[place].2)(change)
        };
        self.host.watch(module, prefix, Box::new(forward));
    }
}

/// What the modules have asked the program for.
#[derive(Default)]
pub struct FakeProgram {
    /// To whom, title and brief.
    pub tasks: Mutex<Vec<(Option<String>, String, String)>>,
    /// The instructions and the text.
    pub asked: Mutex<Vec<(String, String)>>,
    /// What the chat model answers. None if it cannot be reached.
    pub answer: Mutex<Option<String>>,
    /// The ID, the module and the text of what the client is to say.
    pub says: Mutex<Vec<(String, String, String)>>,
    folder: Folder,
}

/// A place in the temporary directory, for as long as this is there.
struct Folder(PathBuf);

impl Default for Folder {
    fn default() -> Self {
        static COUNT: AtomicU64 = AtomicU64::new(0);
        let count = COUNT.fetch_add(1, Ordering::Relaxed);
        Self(env::temp_dir().join(format!("nexus-modules-{}-{count}", process::id())))
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

impl Services for FakeProgram {
    fn assign(&self, to: Option<&str>, title: &str, brief: &str) -> Result<String, Error> {
        let mut tasks = self.tasks.lock().unwrap();
        tasks.push((to.map(Into::into), title.into(), brief.into()));
        Ok(format!("task-{}", tasks.len()))
    }

    fn ask(&self, instructions: &str, text: &str) -> Result<String, Error> {
        let mut asked = self.asked.lock().unwrap();
        asked.push((instructions.into(), text.into()));
        let answer = self.answer.lock().unwrap().clone();
        answer.ok_or_else(|| "the model cannot be reached".into())
    }

    fn directory(&self) -> Option<PathBuf> {
        Some(self.folder.0.clone())
    }
}

impl Voice for FakeProgram {
    fn say(&self, id: &str, module: &str, text: &str) {
        let said = (id.into(), module.into(), text.into());
        self.says.lock().unwrap().push(said);
    }

    fn hush(&self, id: &str) {
        self.says.lock().unwrap().retain(|(one, ..)| one != id);
    }
}

fn setup(plugins: &[Plugin], data: Arc<dyn Data>, program: &Arc<FakeProgram>) -> Setup {
    Setup {
        plugins: plugins.into(),
        closed: Vec::new(),
        data,
        services: program.clone(),
        limits: Limits {
            background: Duration::from_millis(300),
            call: Duration::from_secs(1),
        },
    }
}

/// A client with these modules, which waits only a short time.
pub fn client(plugins: &[Plugin], host: &Arc<FakeHost>, program: &Arc<FakeProgram>) -> Modules {
    client_with(plugins, host.clone(), program)
}

/// The same with data that is reached in another way, such as a [`FakeLine`].
pub fn client_with(plugins: &[Plugin], data: Arc<dyn Data>, program: &Arc<FakeProgram>) -> Modules {
    Modules::client(setup(plugins, data, program), program.clone())
}

/// A worker with these modules, which waits only a short time.
pub fn worker(plugins: &[Plugin], host: &Arc<FakeHost>, program: &Arc<FakeProgram>) -> Modules {
    Modules::worker(setup(plugins, host.clone(), program))
}

/// Wait until this is so, or panic after some seconds.
#[track_caller]
pub fn until(what: &str, mut so: impl FnMut() -> bool) {
    let end = Instant::now() + Duration::from_secs(5);
    while !so() {
        assert!(Instant::now() < end, "still not: {what}");
        thread::sleep(Duration::from_millis(5));
    }
}
