//! Task execution, model calls, tools and memory shared by AI Worker and its modules.

pub mod name;
pub mod own_rules;
mod places;
pub mod told;

pub use places::{Places, Taken};

use serde::{Deserialize, Serialize};
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

pub type Error = Box<dyn std::error::Error + Send + Sync>;

/// The log target of what must never be written to a file, except in a copy for tests: what he hears but nobody says to him, also
/// in his sleep, what is in tasks, and errors that can quote such things.
pub const SPEECH: &str = "speech";

/// Log target for spoken and typed messages to Mr Six and the replies. Write these messages
/// to a file only with the user's consent.
pub const CHAT: &str = "chat";

/// How to log what took this long: a warning if that is too slow. Never log the words of the user with
/// it, but only what it was and how much of it.
pub fn pace(took: Duration, slow: Duration) -> log::Level {
    if took >= slow {
        log::Level::Warn
    } else {
        log::Level::Debug
    }
}

/// Shared by a unit of work and its owner. Implementations check this between chunks.
#[derive(Clone, Default)]
pub struct Cancel(Arc<AtomicBool>);
impl Cancel {
    /// Pieces of one answer share the same cancellation flag.
    pub fn same_work(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
    pub fn cancel(&self) {
        self.0.store(true, Ordering::Release)
    }
    pub fn cancelled(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToolCall {
    pub id: String,
    /// The name of the [`Tool`].
    pub name: String,
    /// A JSON object.
    pub arguments: serde_json::Value,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Delta {
    Text(String),
    Call(ToolCall),
}

/// The model has too much to do right now, so the user can only wait or have another one too.
#[derive(Debug)]
pub struct Busy {
    pub text: String,
    /// How long it wants to be left alone, if that is known.
    pub wait: Option<Duration>,
}

impl Busy {
    /// Whether it is worth waiting for. While a day's share is spent, for example, it is not.
    pub fn soon(&self) -> bool {
        self.wait
            .is_none_or(|wait| wait <= Duration::from_secs(10 * 60))
    }
}

impl std::fmt::Display for Busy {
    fn fmt(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
        formatter.write_str(&self.text)
    }
}

impl std::error::Error for Busy {}

/// The model cannot be reached now, because the computer that has it is not there.
#[derive(Debug)]
pub struct Away(pub String);

impl std::fmt::Display for Away {
    fn fmt(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for Away {}

/// Return once the stream ends. Fail with [`Away`] or [`Busy`] if asking again later can help, see
/// [`Busy::soon`]. The model may call these tools. Emit its calls only once they are
/// complete, and none at all without tools.
pub trait Brain: Send + Sync {
    fn answer(
        &self,
        messages: &[Message],
        tools: &[Tool],
        cancel: &Cancel,
        emit: &mut dyn FnMut(Delta),
    ) -> Result<(), Error>;

    /// The same for work in the background. Where requests have to wait for each other, those of
    /// [`Brain::answer`] go first, because the user waits for them.
    fn answer_behind(
        &self,
        messages: &[Message],
        tools: &[Tool],
        cancel: &Cancel,
        emit: &mut dyn FnMut(Delta),
    ) -> Result<(), Error> {
        self.answer(messages, tools, cancel, emit)
    }

    /// The next question will probably begin with these, and nobody waits yet. One that needs long to read them can
    /// do so now. This returns at once.
    fn prepare(&self, _messages: Vec<Message>, _tools: Vec<Tool>) {}
}

/// What can be seen of one who works, besides the progress.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Standing {
    /// The task has reached it, but it has not taken it on.
    NotTaken,
    Working,
    /// It has asked something that only the user can answer. The question is the last progress.
    Asking,
    /// It has stopped working without a result.
    Stopped,
    /// It is not there any more.
    Gone,
}

/// How a running job reaches the user.
pub trait Contact {
    fn progress(&mut self, text: String);

    /// A tool step started. Names may come from an untrusted model or server.
    fn tool_step(&mut self, _name: &str) {}

    /// Shown like progress, but nothing has moved: for how long it has been quiet, for example.
    fn still(&mut self, text: String) {
        self.progress(text);
    }

    /// What there is of the result while the rest takes long. The user hears it.
    fn so_far(&mut self, text: String) {
        self.progress(text);
    }

    /// How the one who works stands, if that can be seen from outside. It is not shown, but tells the user
    /// more, and some of it sooner, if nothing comes any more. Say it again as often as you like.
    fn stands(&mut self, _standing: Standing) {}

    /// Something for the record of the task that is too much for the user to follow, like the result of
    /// a tool.
    fn note(&mut self, _text: String) {}

    /// What the user may want to know later about the result, beyond what is said aloud.
    fn details(&mut self, text: String) {
        self.note(text);
    }

    /// What the user has added to the task since the last time. Ask between two steps.
    fn added(&mut self) -> Option<String> {
        None
    }

    /// The words with which the user asked for the task, as they were heard. Empty if nobody knows.
    fn heard(&self) -> &str {
        ""
    }

    /// Whether the user can be asked something in the middle of the task: a question shows up at once,
    /// see [`Standing::Asking`], and the answer comes with [`Contact::added`].
    fn answers(&self) -> bool {
        false
    }

    /// The number of the task, which stays the same when it goes on after a restart. Zero if nobody knows.
    fn number(&self) -> u64 {
        0
    }
}

/// What the brain has made of the words of the user, and the words themselves, because it may have
/// understood them wrongly.
pub fn with_words(text: &str, heard: &str) -> String {
    if heard.is_empty() || heard == text {
        return text.into();
    }
    format!("{text}\n\n用户的原话（语音识别，可能有错字）：{heard}")
}

/// Carries out one job that the user has asked for. Cancellation is independent of speech.
pub trait Worker: Send + Sync {
    fn run(&self, task: &str, cancel: &Cancel, contact: &mut dyn Contact) -> Result<String, Error>;

    /// Hand on what the user says in a conversation, word for word: this first, and then what comes with
    /// [`Contact::added`]. The answers go back with [`Contact::note`], and [`Contact::still`] tells what is
    /// in the way. This lasts until the user ends it. Only for a [`Helper`] that talks.
    fn talk(
        &self,
        _first: Option<String>,
        _cancel: &Cancel,
        _contact: &mut dyn Contact,
    ) -> Result<String, Error> {
        Err("this helper does not talk".into())
    }

    /// Bring this to a [`Helper`] that talks, word for word and without a task, and wait for the answer.
    /// Call `sent` once it is there. None if no answer has come for a long time.
    fn message(
        &self,
        _text: &str,
        _cancel: &Cancel,
        _sent: &mut dyn FnMut(),
    ) -> Result<Option<String>, Error> {
        Err("this helper gets no messages".into())
    }

    /// Whether a task can start now. Mr Six only offers to run tasks when this is true.
    fn ready(&self) -> bool {
        true
    }
}

/// Somebody who can get a task.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Helper {
    /// Unique. The user and the brain call it by this name.
    pub name: String,
    /// What it can do and where, for the brain.
    pub about: String,
    /// How many tasks it can do at the same time.
    pub places: usize,
    /// It gets only the tasks that name it: the user has not turned it on for others, or it is busy with
    /// something of its own.
    pub named_only: bool,
    /// It belongs to Mr Six, so he speaks of it as himself.
    pub himself: bool,
    /// It can also have a conversation with the user, see [`Worker::talk`], and gets
    /// messages, see [`Worker::message`].
    pub talks: bool,
    /// Which program it is, such as claude or codex, for its picture. Nothing depends on it.
    pub client: Option<String>,
    /// What it runs on, for a picture. None if that is not known.
    pub host: Option<Host>,
}

/// What somebody runs on, as far as the user cares.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Host {
    /// With Windows or Linux.
    Computer,
    Mac,
    Phone,
    Cloud,
}

impl Host {
    /// This one, if it is no phone.
    pub fn here() -> Self {
        if cfg!(target_os = "macos") {
            Self::Mac
        } else {
            Self::Computer
        }
    }
}

/// Everybody who can get tasks.
pub trait Staff: Send + Sync {
    /// Those who could begin a task now if they had none, the preferred one first. This must return at
    /// once.
    fn helpers(&self) -> Vec<Helper>;

    /// The names of those who are not there now. Whoever speaks to one of them speaks to nobody else.
    fn absent(&self) -> Vec<String> {
        Vec::new()
    }

    /// The one with this name, unless it has gone.
    fn worker(&self, name: &str) -> Option<Arc<dyn Worker>>;

    /// Whether a task can be handed to them now. If not, the program refuses it at once.
    fn reachable(&self) -> bool {
        true
    }

    /// What everybody counts with who hands out tasks to them. None if only one does.
    fn places(&self) -> Option<Places> {
        None
    }
}

/// A worker returns this error if it has not begun with the task, so that somebody else can do it.
#[derive(Debug)]
pub struct NotBegun(pub String);

impl std::fmt::Display for NotBegun {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for NotBegun {}

/// One remembered fact or preference from earlier conversations.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Note {
    pub id: u64,
    /// In seconds since 1970.
    pub time: i64,
    pub text: String,
}

/// One completed turn of a real conversation (never from sleeping/uncalled speech).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Exchange {
    /// In seconds since 1970.
    pub time: i64,
    pub user: String,
    pub assistant: String,
}

/// Long-term memory of earlier conversations, outlasting the program.
pub trait Recall: Send + Sync {
    /// Recent exchanges within `max_age_secs` for resuming short-term context on startup.
    fn recent_exchanges(&self, limit: usize, max_age_secs: i64) -> Result<Vec<Exchange>, Error>;
    /// Local-only lookup of notes relevant to `query` (plus recent pinned notes). Must never make
    /// network calls.
    fn recall(&self, query: &str) -> Result<Vec<Note>, Error>;
    /// All notes, the newest first, for another device that recalls by itself.
    fn notes(&self) -> Result<Vec<Note>, Error>;
    /// Persist one completed exchange of a real conversation.
    fn remember(&self, exchange: Exchange) -> Result<(), Error>;
}

/// Remembers nothing, for tests or when the user turns memory off.
#[derive(Default)]
pub struct NoRecall;

impl Recall for NoRecall {
    fn recent_exchanges(&self, _: usize, _: i64) -> Result<Vec<Exchange>, Error> {
        Ok(Vec::new())
    }
    fn recall(&self, _: &str) -> Result<Vec<Note>, Error> {
        Ok(Vec::new())
    }
    fn notes(&self) -> Result<Vec<Note>, Error> {
        Ok(Vec::new())
    }
    fn remember(&self, _: Exchange) -> Result<(), Error> {
        Ok(())
    }
}

/// Something that a brain can use while it answers.
#[derive(Clone, Debug, PartialEq)]
pub struct Tool {
    /// Unique, and only ASCII letters, digits, `_` and `-`, at most 64 of them.
    pub name: String,
    /// What it does, for the model.
    pub description: String,
    /// The JSON schema of the arguments, which is an object.
    pub parameters: serde_json::Value,
}

/// The tools that the user has added.
pub trait Toolbox: Send + Sync {
    /// Those that can be used now. This must return at once.
    fn tools(&self) -> Vec<Tool>;

    /// How to use the tools that are there now, for the model, as far as it is not in their descriptions.
    fn guides(&self) -> Vec<String> {
        Vec::new()
    }

    /// Use one, and return its result as a text for the model. Return soon after a cancellation. The
    /// `session` is the same for everything that one task does.
    fn call(
        &self,
        session: &str,
        name: &str,
        arguments: &serde_json::Value,
        cancel: &Cancel,
    ) -> Result<Output, Error>;
}

/// A picture that the model can look at.
#[derive(Clone, PartialEq, Eq)]
pub struct Image {
    /// Such as `image/png`.
    pub mime: String,
    /// In Base64.
    pub data: String,
}

impl std::fmt::Debug for Image {
    fn fmt(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(formatter, "{} of {} characters", self.mime, self.data.len())
    }
}

/// What a tool gives.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Output {
    pub text: String,
    pub images: Vec<Arc<Image>>,
}

impl<T: Into<String>> From<T> for Output {
    fn from(text: T) -> Self {
        Self {
            text: text.into(),
            images: Vec::new(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    System,
    User,
    Assistant,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct Message {
    pub role: Role,
    pub content: String,
    /// The use of a tool, with its result as the content, in one indivisible history entry. How a
    /// task goes on is in the first message instead.
    #[serde(skip)]
    pub tool: Option<ToolCall>,
    /// What the tool has shown. A service gets them in its own way, if its model can see.
    #[serde(skip)]
    pub images: Vec<Arc<Image>>,
    /// The model has called this tool in the same answer as that of the message before.
    #[serde(skip)]
    pub joined: bool,
}
