//! What a module can do, and how it is plugged in and pulled out.
//!
//! A module is a [`Plugin`] that makes a [`Module`]. It uses its [`Context`] for everything outside of
//! itself, so it does not know which program loads it. A program loads the modules with [`Modules`] and
//! brings what is in [`program`]. How to write a module: copy `modules/example`.

mod bridge;
mod load;
pub mod program;
pub mod testing;

pub use load::{Limits, Modules, Setup, State};

use load::{Job, Parts, Run};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::BTreeMap,
    fs,
    path::PathBuf,
    sync::{Arc, mpsc::Sender},
};

pub type Error = Box<dyn std::error::Error + Send + Sync>;

/// The program that loads a module.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Loader {
    /// For what goes with the conversation.
    Client,
    /// For what goes on while the client is closed.
    Worker,
}

/// A module as it is in the list of the installed ones.
#[derive(Clone, Copy)]
pub struct Plugin {
    /// Unique. Up to 48 lowercase letters, digits and hyphens, and not `modules`.
    pub name: &'static str,
    pub loader: Loader,
    /// Runs in the thread of the module, at every start. The Host may not be there yet, so begin with
    /// [`Context::watch`] and not with [`Context::get`].
    pub start: fn(Context) -> Result<Box<dyn Module>, Error>,
}

/// All of this runs in the thread of the module, one after the other. A module that does something slow,
/// such as [`Context::ask`] in [`Module::event`], does it in a thread of its own with a clone of the
/// [`Context`], because until then it gives no background and carries out no command.
///
/// After everything but [`Module::background`] with words, the program looks at the commands and the list
/// again, so they only have to tell how it is now, and quickly.
pub trait Module {
    /// What the chat model can ask of this module.
    fn commands(&self) -> Vec<Command> {
        Vec::new()
    }

    /// Carry out one of the commands. The chat model reads the text or the error.
    fn call(&mut self, call: &Call) -> Result<String, Error> {
        Err(format!("there is no command {}", call.command).into())
    }

    /// A few sentences for the chat model before it answers these words of the user. In the worker the words
    /// are empty, and what is returned is used until it changes.
    fn background(&mut self, _words: &str) -> Option<String> {
        None
    }

    /// The page of this module in the window.
    fn list(&self) -> Option<Page> {
        None
    }

    fn event(&mut self, _event: &Event) {}
}

/// Something that the chat model can call.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Command {
    /// Only ASCII letters, digits, `_` and `-`. The model sees `<module>__<name>`, which has at most 64.
    pub name: String,
    /// What it does, for the model.
    pub description: String,
    /// The JSON schema of the arguments, which is an object.
    pub parameters: Value,
    /// If the user says exactly one of these, this is carried out without the chat model. Its arguments are
    /// `{}` then, and what he has said is the last of [`Call::said`]. Offer them only while they mean this
    /// command, because the model does not hear of them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub phrases: Vec<String>,
}

impl Command {
    /// Whether the words are one of the phrases, whatever marks and spaces are around them.
    pub fn is_meant_by(&self, words: &str) -> bool {
        let bare = |text| str::trim_matches(text, |c: char| !c.is_alphanumeric());
        let words = bare(words);
        !words.is_empty() && self.phrases.iter().any(|phrase| bare(phrase) == words)
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Call {
    /// The name of the [`Command`].
    pub command: String,
    pub arguments: Value,
    /// The last texts of the user, the latest at the end, to check what the model has made of them. Empty
    /// if he has pressed a [`Button`].
    pub said: Vec<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Page {
    pub title: String,
    pub rows: Vec<Row>,
    /// For the whole page.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub buttons: Vec<Button>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Row {
    pub text: String,
    /// Smaller, below or beside the text. Can be empty.
    pub detail: String,
    /// For this row.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub buttons: Vec<Button>,
}

/// Pressing it carries out a command of the module.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Button {
    pub text: String,
    /// The name of a [`Command`] that the module offers now. In [`Modules::lists`] it is the one that
    /// [`Modules::call`] takes.
    pub command: String,
    pub arguments: Value,
}

/// Something that has happened. More can be added: a module ignores what it does not know.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub enum Event {
    /// The user has said something and got an answer. Only in the client, and never from his sleep.
    Exchange {
        user: String,
        assistant: String,
    },
    /// There is a new task, or a task has changed.
    Task(Task),
    /// The Host is there. A module that starts later gets this first.
    Connected,
    Disconnected,
    /// The module's own data, after [`Context::watch`] with this prefix.
    Data {
        prefix: String,
        change: Change,
    },
    /// About once a second, to look at the clock.
    Tick,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Task {
    pub id: String,
    pub title: String,
    /// In the words of the Host.
    pub status: String,
    /// The latest report. Can be empty.
    pub report: String,
}

/// What a watch tells: first [`Change::All`], then every change in order, and [`Change::All`] again after
/// each new connection to the Host.
#[derive(Clone, Debug, PartialEq)]
pub enum Change {
    /// Everything there is. It replaces all that was told before.
    All(Vec<(String, Value)>),
    Put {
        key: String,
        value: Value,
    },
    Deleted {
        key: String,
    },
}

impl Change {
    /// Bring a copy of what is watched up to date.
    pub fn apply(&self, copy: &mut BTreeMap<String, Value>) {
        match self {
            Self::All(items) => *copy = items.iter().cloned().collect(),
            Self::Put { key, value } => {
                copy.insert(key.clone(), value.clone());
            }
            Self::Deleted { key } => {
                copy.remove(key);
            }
        }
    }
}

/// What a module can use. Clones can go to other threads. Once the module is closed or has failed,
/// everything returns an error, so such a thread ends by itself.
#[derive(Clone)]
pub struct Context {
    name: &'static str,
    parts: Arc<Parts>,
    run: Arc<Run>,
    jobs: Sender<Job>,
}

impl Context {
    fn open(&self) -> Result<&Parts, Error> {
        if self.run.alive() {
            Ok(&self.parts)
        } else {
            Err("the module is closed".into())
        }
    }

    /// The keys are the module's own: no other module can read or change them.
    pub fn get(&self, key: &str) -> Result<Option<Value>, Error> {
        self.open()?.data.get(self.name, key)
    }

    pub fn put(&self, key: &str, value: Value) -> Result<(), Error> {
        self.open()?.data.put(self.name, key, value)
    }

    pub fn delete(&self, key: &str) -> Result<(), Error> {
        self.open()?.data.delete(self.name, key)
    }

    /// Everything whose key begins with this, in the order of the keys.
    pub fn list(&self, prefix: &str) -> Result<Vec<(String, Value)>, Error> {
        self.open()?.data.list(self.name, prefix)
    }

    /// Get [`Event::Data`] for the keys that begin with this. This also works before the Host is there.
    pub fn watch(&self, prefix: &str) -> Result<(), Error> {
        let (run, jobs, own) = (self.run.clone(), self.jobs.clone(), prefix.to_string());
        let tell = move |change| {
            let prefix = own.clone();
            run.alive()
                && jobs
                    .send(Job::Event(Event::Data { prefix, change }))
                    .is_ok()
        };
        self.open()?.data.watch(self.name, prefix, Box::new(tell));
        Ok(())
    }

    /// A directory of the module on this computer, which is there. For copies that have to be there without
    /// the Host.
    pub fn directory(&self) -> Result<PathBuf, Error> {
        let all = self.open()?.services.directory();
        let own = all
            .ok_or("the program has no directory for modules")?
            .join(self.name);
        fs::create_dir_all(&own)?;
        Ok(own)
    }

    /// Let the client say this when the time is right. Returns an ID for [`Context::hush`].
    pub fn say(&self, text: &str) -> Result<String, Error> {
        bridge::say(self.open()?, self.name, text)
    }

    /// Do not say this any more. It is no error if it was already said.
    pub fn hush(&self, id: &str) -> Result<(), Error> {
        bridge::unsay(self.open()?, id)
    }

    /// Hand out a task, to this session or to whoever the Host picks. Returns the ID of the task.
    /// The Host cannot pick yet, so without a session this is an error for now.
    pub fn assign(&self, to: Option<&str>, title: &str, brief: &str) -> Result<String, Error> {
        self.open()?.services.assign(to, title, brief)
    }

    /// Ask the chat model that the user has set, and wait for the whole answer.
    pub fn ask(&self, instructions: &str, text: &str) -> Result<String, Error> {
        self.open()?.services.ask(instructions, text)
    }
}
