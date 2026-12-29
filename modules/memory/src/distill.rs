//! Writes the exchanges down in the Host, and makes notes of them with the chat model of the user.
//!
//! All of this is slow, so it has a thread of its own. An exchange waits here until the Host has it, and
//! there until notes were made of it, however long the Host or the model is away. Nothing of what the
//! user says gets into the log.
//!
//! Several clients share the exchanges. The one that makes notes puts its `turn/` first and then looks for
//! those of others: of two that begin at the same time, at least one sees the other and gives way. It does
//! this again before it writes, because it may have taken so long that another one went ahead.

use crate::{
    filter::{clean_note, looks_secret},
    keys::{self, NOTE, TALK, TURN, now, within},
};
use nexus_core::{Exchange, Note};
use nexus_module::{Context, Error};
use serde_json::{Value, json};
use std::{
    collections::{HashSet, VecDeque},
    sync::{Arc, Condvar, Mutex, MutexGuard},
    thread,
    time::{Duration, Instant},
};

/// How many recent existing notes to show the model for deduplication.
const EXISTING_CONTEXT: usize = 30;
/// Maximum exchanges distilled in a single batch.
pub const BATCH: usize = 12;
/// Fewer than [`Pace::enough`] are enough once the oldest has waited this long.
const OLD_SECS: i64 = 12 * 3600;
/// Retention policy for the exchanges that wait: at most 30 days and 500 turns.
pub const MAX_EXCHANGE_AGE_SECS: i64 = 30 * 24 * 3600;
pub const MAX_EXCHANGES: usize = 500;
/// A client that has had its turn for this long, in seconds, may be gone, so others can go ahead.
const TURN_SECS: i64 = 10 * 60;

const INSTRUCTIONS: &str = "\
你是记忆整理助手。下面是一段用户和语音伙伴之间的真实对话，以及已经记住的要点列表。\
请从中提炼出值得跨天长期记住的新要点（例如用户的喜好、身份/称呼、常用项目或目录、习惯、明确约定或持续关注的事）。\
不要记寒暄、一次性问答、临时状态、用户要求忘掉的事或已有要点里已经说过的事。\
每条要点用一句简短中文（不超过 80 字），只输出一个 JSON 字符串数组，例如 [\"用户喜欢用 Rust\"]；\
如果没有值得长期记住的新内容，只输出 []。不要输出任何其他文字或 Markdown。";

#[derive(Clone, Copy)]
pub struct Pace {
    /// Brief pause after an exchange before distilling, so rapid follow-up questions are not held up and
    /// rate limits have breathing room.
    pub calm: Duration,
    /// Ask only when this many exchanges wait. Each request can hold up the next question of the user.
    pub enough: usize,
    /// How long to wait after the model could not be reached. The next exchange ends this too.
    pub retry: Duration,
    /// How long to leave another client its turn, at least.
    pub busy: Duration,
}

pub const PACE: Pace = Pace {
    calm: Duration::from_secs(4),
    enough: 6,
    retry: Duration::from_secs(5 * 60),
    busy: Duration::from_secs(30),
};

/// An exchange that is not in the Host yet.
struct Waiting {
    /// None if the Host was never there, so nobody knows.
    era: Option<String>,
    name: String,
    talk: Exchange,
}

#[derive(Default)]
struct State {
    waiting: VecDeque<Waiting>,
    /// How many exchanges there were.
    count: u64,
    /// There may be something of an earlier era.
    sweep: bool,
    /// There is something to do now.
    poked: bool,
    quit: bool,
}

/// Its thread ends when this is dropped.
pub struct Distiller(Arc<Shared>);

struct Shared {
    context: Context,
    pace: Pace,
    /// The name of this client, new at each start.
    me: String,
    state: Mutex<State>,
    changed: Condvar,
}

/// What came of an attempt to make notes.
enum Outcome {
    /// There are more exchanges.
    More,
    Nothing,
    /// It is the turn of another client.
    Busy,
}

type Talks = Vec<(String, Exchange)>;

impl Distiller {
    pub fn start(context: Context, pace: Pace) -> Result<Self, Error> {
        let shared = Arc::new(Shared {
            context,
            pace,
            me: format!("{:016x}", keys::random()),
            state: Mutex::default(),
            changed: Condvar::new(),
        });
        let own = shared.clone();
        thread::Builder::new()
            .name("memory-distill".into())
            .spawn(move || own.run())?;
        Ok(Self(shared))
    }

    /// Keep an exchange until notes are made of it. `era` is the one in which it was said, if known.
    pub fn add(&self, era: Option<String>, talk: Exchange) {
        let mut state = self.0.lock();
        state.count += 1;
        let name = format!("{:010}-{}-{:06}", talk.time, self.0.me, state.count);
        state.waiting.push_back(Waiting { era, name, talk });
        if state.waiting.len() > MAX_EXCHANGES {
            state.waiting.pop_front();
        }
        self.0.poke(state);
    }

    /// The Host is there, or the memory was cleared.
    pub fn sweep(&self) {
        let mut state = self.0.lock();
        state.sweep = true;
        self.0.poke(state);
    }
}

impl Drop for Distiller {
    fn drop(&mut self) {
        self.0.lock().quit = true;
        self.0.changed.notify_all();
    }
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|error| error.into_inner())
    }

    fn poke(&self, mut state: MutexGuard<State>) {
        state.poked = true;
        self.changed.notify_all();
    }

    fn run(&self) {
        let mut due = Instant::now() + self.pace.calm;
        loop {
            let state = self.lock();
            let left = due.saturating_duration_since(Instant::now());
            let (mut state, _) = self
                .changed
                .wait_timeout_while(state, left, |state| !state.poked && !state.quit)
                .unwrap_or_else(|error| error.into_inner());
            if state.quit {
                return;
            }
            let poked = std::mem::take(&mut state.poked);
            drop(state);
            if let Err(error) = self.store().and_then(|()| self.sweep()) {
                log::debug!("the exchanges wait for the Host: {error}");
            }
            if poked {
                due = Instant::now() + self.pace.calm;
                continue;
            }
            let wait = match self.distill() {
                Ok(Outcome::More) => Duration::ZERO,
                Ok(Outcome::Nothing) => self.pace.retry,
                // Not the same time in every client, or they would give way to each other forever.
                Ok(Outcome::Busy) => {
                    let more = (keys::random() % 1000) as f64 / 1000.0;
                    self.pace.busy.mul_f64(1.0 + more)
                }
                Err(error) => {
                    log::warn!("cannot make notes of the conversation, will retry: {error}");
                    self.pace.retry
                }
            };
            due = Instant::now() + wait;
        }
    }

    /// Bring what waits here to the Host.
    fn store(&self) -> Result<(), Error> {
        if self.lock().waiting.is_empty() {
            return Ok(());
        }
        let era = keys::era(&self.context)?;
        loop {
            let (key, value) = {
                let mut state = self.lock();
                let cleared =
                    |one: &Waiting| one.era.as_ref().is_some_and(|earlier| *earlier != era);
                state.waiting.retain(|one| !cleared(one));
                let Some(first) = state.waiting.front() else {
                    break;
                };
                let key = within(TALK, &era) + &first.name;
                (key, keys::talk_value(&first.talk))
            };
            // Again under the same key if the answer of the Host gets lost.
            self.context.put(&key, value)?;
            let mut state = self.lock();
            if state
                .waiting
                .front()
                .is_some_and(|one| key.ends_with(&one.name))
            {
                state.waiting.pop_front();
            }
        }
        if keys::era(&self.context)? != era {
            self.lock().sweep = true;
        }
        Ok(())
    }

    /// Delete what is of earlier eras. Nobody sees it any more.
    fn sweep(&self) -> Result<(), Error> {
        if !std::mem::take(&mut self.lock().sweep) {
            return Ok(());
        }
        let clean = || -> Result<(), Error> {
            for kind in [NOTE, TALK] {
                let all = self.context.list(kind)?;
                // Asked after the list, so nothing in the list can be of a later era.
                let current = within(kind, &keys::era(&self.context)?);
                for (key, _) in all.iter().filter(|(key, _)| !key.starts_with(&current)) {
                    self.context.delete(key)?;
                }
            }
            Ok(())
        };
        clean().inspect_err(|_| self.lock().sweep = true)
    }

    /// The exchanges that wait in the Host, the oldest first. What is too old or too much goes.
    fn talks(&self, era: &str) -> Result<Talks, Error> {
        let mut talks = Vec::new();
        for (key, value) in self.context.list(&within(TALK, era))? {
            match keys::read_talk(&value) {
                Some(talk) if talk.time >= now() - MAX_EXCHANGE_AGE_SECS => talks.push((key, talk)),
                _ => self.context.delete(&key)?,
            }
        }
        let spare = talks.len().saturating_sub(MAX_EXCHANGES);
        for (key, _) in talks.drain(..spare) {
            self.context.delete(&key)?;
        }
        Ok(talks)
    }

    fn enough(&self, talks: &Talks) -> bool {
        let oldest = talks.first();
        talks.len() >= self.pace.enough
            || oldest.is_some_and(|(_, talk)| talk.time < now() - OLD_SECS)
    }

    /// Returns false if another client has its turn.
    fn take_turn(&self) -> Result<bool, Error> {
        let own = format!("{TURN}{}", self.me);
        self.context
            .put(&own, json!({"until": now() + TURN_SECS}))?;
        for (key, value) in self.context.list(TURN)? {
            if key == own {
                continue;
            }
            if value["until"].as_i64().is_some_and(|until| until > now()) {
                self.context.delete(&own)?;
                return Ok(false);
            }
            self.context.delete(&key)?;
        }
        Ok(true)
    }

    fn distill(&self) -> Result<Outcome, Error> {
        let era = keys::era(&self.context)?;
        if !self.enough(&self.talks(&era)?) {
            return Ok(Outcome::Nothing);
        }
        if !self.take_turn()? {
            return Ok(Outcome::Busy);
        }
        let outcome = self.make_notes(&era);
        let ended = self.context.delete(&format!("{TURN}{}", self.me));
        let outcome = outcome?;
        ended?;
        Ok(outcome)
    }

    fn make_notes(&self, era: &str) -> Result<Outcome, Error> {
        // Another client may have made notes of them just before.
        let mut talks = self.talks(era)?;
        if !self.enough(&talks) {
            return Ok(Outcome::Nothing);
        }
        let more = talks.len() > BATCH;
        talks.truncate(BATCH);
        let raw = self
            .context
            .ask(INSTRUCTIONS, &prompt(&talks, &self.notes(era)?))?;

        if keys::era(&self.context)? != era {
            log::debug!("the memory was cleared meanwhile, so nothing is noted");
            return Ok(Outcome::More);
        }
        // Another client may just have looked whether it can go ahead. That is no reason to ask again.
        let mut tries = 0;
        while !self.take_turn()? {
            tries += 1;
            if tries == 10 {
                return Ok(Outcome::Busy);
            }
            thread::sleep(Duration::from_millis(10 + keys::random() % 20));
        }
        let there: HashSet<String> = self.talks(era)?.into_iter().map(|(key, _)| key).collect();
        if !talks.iter().all(|(key, _)| there.contains(key)) {
            log::debug!("another client was faster, so nothing is noted");
            return Ok(Outcome::More);
        }
        match parse_notes(&raw) {
            Some(texts) => {
                let mut known: HashSet<u64> =
                    self.notes(era)?.into_iter().map(|note| note.id).collect();
                let mut saved = 0;
                for text in texts {
                    let text = clean_note(&text);
                    let note = keys::note(text, now());
                    if note.text.is_empty() || looks_secret(&note.text) || !known.insert(note.id) {
                        continue;
                    }
                    // If the memory is cleared right now, this is of an earlier era and nobody sees it.
                    self.context
                        .put(&keys::note_key(era, note.id), keys::note_value(&note))?;
                    saved += 1;
                }
                log::info!("made {saved} notes of {} exchanges", talks.len());
            }
            // Avoid retrying a permanently unparseable batch in a tight loop.
            None => log::warn!(
                "the notes are unreadable JSON ({} chars); skipping {} exchanges",
                raw.chars().count(),
                talks.len()
            ),
        }
        for (key, _) in &talks {
            self.context.delete(key)?;
        }
        if keys::era(&self.context)? != era {
            self.lock().sweep = true;
            return Ok(Outcome::More);
        }
        Ok(if more {
            Outcome::More
        } else {
            Outcome::Nothing
        })
    }

    /// The newest first, from the Host, because the copy may be behind.
    fn notes(&self, era: &str) -> Result<Vec<Note>, Error> {
        let all = self.context.list(&within(NOTE, era))?;
        let read = |(key, value): (String, Value)| keys::read_note(era, &key, &value);
        let mut notes: Vec<Note> = all.into_iter().filter_map(read).collect();
        notes.sort_by_key(|note| std::cmp::Reverse((note.time, note.id)));
        Ok(notes)
    }
}

fn prompt(talks: &Talks, existing: &[Note]) -> String {
    let mut text = String::new();
    if !existing.is_empty() {
        text.push_str("已记住的要点：\n");
        for note in existing.iter().take(EXISTING_CONTEXT) {
            text.push_str(&format!("- {}\n", note.text));
        }
        text.push('\n');
    }
    text.push_str("新对话：\n");
    for (_, talk) in talks {
        text.push_str(&format!("用户：{}\n伙伴：{}\n", talk.user, talk.assistant));
    }
    text
}

fn parse_notes(raw: &str) -> Option<Vec<String>> {
    let trimmed = raw.trim();
    let trimmed = trimmed
        .strip_prefix("```json")
        .or_else(|| trimmed.strip_prefix("```"))
        .map(|s| s.trim().strip_suffix("```").unwrap_or(s).trim())
        .unwrap_or(trimmed);
    let start = trimmed.find('[')?;
    let end = trimmed.rfind(']')?;
    if end < start {
        return None;
    }
    serde_json::from_str::<Vec<String>>(&trimmed[start..=end]).ok()
}
