//! The copy of the reminders on this device: what is due here, and how far it has rung.

use crate::{
    clock::{Clock, System},
    record::{self, Live, Record},
    say, tools,
    when::{self, When},
};
use chrono::{Days, NaiveDateTime, NaiveTime, Timelike, Weekday};
use nexus_language::tr;
use nexus_module::{Button, Call, Change, Command, Error, Page};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashSet},
    fs,
    io::Write,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, MutexGuard, Weak,
        atomic::{AtomicUsize, Ordering},
    },
};

const VERSION: u32 = 1;
/// He rings this often if nobody answers, and waits this long in between.
const RINGS: u32 = 3;
const PAUSE: i64 = 60_000;
/// What comes this late was missed: the computer slept, or the program did not run.
const LATE: i64 = 60_000;
/// How long an acknowledgment can still refer to the last reminder that rang.
const ANSWER: i64 = 120_000;
/// A clock that is wrong by less than this was not set by anybody.
const DRIFT: i64 = 1500;
/// A daily reminder can be no further away than this, except after the clock was set back.
const DAY: i64 = 27 * 3_600_000;
/// He says this many at once.
const SPOKEN: usize = 5;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Reminder {
    /// The number of it on this device.
    pub id: u64,
    /// The name of it everywhere.
    name: String,
    /// Empty if the user only wants to be called.
    pub text: String,
    pub when: When,
    /// Ring once more then, because nobody has answered or the user wants it later.
    pub again: Option<i64>,
    /// How often he has rung since it was due.
    rings: u32,
    /// When he rang last.
    rung: Option<i64>,
    /// When it was due for which he has rung.
    since: Option<i64>,
    /// He has rung, and nobody has answered.
    pub open: bool,
    /// Whether it was missed, once it is due.
    #[serde(skip)]
    missed: Option<bool>,
    /// See [`Live`].
    later: Option<i64>,
    done: Option<i64>,
    /// See [`Record`].
    changed: i64,
    /// The time comes from the clock of this device.
    mine: bool,
    /// The Host has it like this.
    sent: bool,
}

impl Reminder {
    /// When it is due next. None if he has rung often enough.
    pub fn due(&self, clock: &dyn Clock) -> Option<i64> {
        let main = match self.when {
            When::Daily { next, .. } | When::Weekly { next, .. } => Some(clock.time(next)),
            _ if self.has_rung() => None,
            When::After(time) => Some(time),
            When::At(time) => Some(clock.time(time)),
        };
        self.again.into_iter().chain(main).min()
    }

    /// What comes only once has rung, here or where the user has answered it.
    fn has_rung(&self) -> bool {
        self.rung.is_some() || self.done.is_some()
    }

    fn is_open_since(&self, since: i64) -> bool {
        self.open && self.rung >= Some(since)
    }

    /// He need not ring any more for what was due.
    fn settle(&mut self) {
        (self.open, self.rings, self.again) = (false, 0, self.later);
    }

    /// The user has answered.
    fn answer(&mut self, now: i64) {
        self.done = Some(self.since.map_or(now, |since| since.max(now)));
        self.later = None;
        self.settle();
        self.touch(now);
    }

    pub fn put_off(&mut self, time: i64, now: i64) {
        self.answer(now);
        (self.later, self.again, self.mine) = (Some(time), Some(time), true);
    }

    /// Begin anew with another time.
    pub fn set(&mut self, when: When) {
        (self.when, self.mine) = (when, true);
        (self.rung, self.since, self.missed) = (None, None, None);
        (self.later, self.done) = (None, None);
        self.settle();
    }

    /// The user has changed it.
    pub fn touch(&mut self, now: i64) {
        self.changed = now.max(self.changed + 1);
        self.sent = false;
    }

    fn record(&self) -> Record {
        Record {
            changed: self.changed,
            reminder: Some(Live {
                text: self.text.clone(),
                when: self.when.without_next(),
                later: self.later,
                done: self.done,
            }),
        }
    }

    pub fn is_recurring(&self) -> bool {
        matches!(self.when, When::Daily { .. } | When::Weekly { .. })
    }
}

/// One that is over, see [`Record`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Gone {
    changed: i64,
    sent: bool,
}

/// What is in the file.
#[derive(Clone, Default, PartialEq, Serialize, Deserialize)]
pub(crate) struct Content {
    version: u32,
    /// The last number that was given to a reminder. None is used twice.
    last: u64,
    pub reminders: Vec<Reminder>,
    /// By its name.
    gone: BTreeMap<String, Gone>,
}

impl Content {
    pub fn add(&mut self, text: String, when: When, now: i64) {
        let mine = Reminder {
            mine: true,
            ..self.reminder(record::new_name(), text, when)
        };
        self.reminders.push(Reminder {
            changed: now,
            ..mine
        });
    }

    fn reminder(&mut self, name: String, text: String, when: When) -> Reminder {
        self.last += 1;
        Reminder {
            id: self.last,
            name,
            text,
            when,
            again: None,
            rings: 0,
            rung: None,
            since: None,
            open: false,
            missed: None,
            later: None,
            done: None,
            changed: 0,
            mine: false,
            sent: false,
        }
    }

    fn remove(&mut self, now: i64, which: impl Fn(&Reminder) -> bool) {
        for mut reminder in self.reminders.extract_if(.., |one| which(one)) {
            reminder.touch(now);
            let (changed, sent) = (reminder.changed, false);
            self.gone.insert(reminder.name, Gone { changed, sent });
        }
    }

    /// Close those that he has rung for since then. What comes only once is over.
    fn settle(&mut self, since: i64, now: i64) {
        self.remove(now, |one| one.is_open_since(since) && !one.is_recurring());
        for reminder in &mut self.reminders {
            if reminder.is_open_since(since) {
                reminder.answer(now);
            }
        }
    }

    fn put_off(&mut self, since: i64, time: i64, now: i64) {
        for reminder in &mut self.reminders {
            if reminder.is_open_since(since) {
                reminder.put_off(time, now);
            }
        }
    }

    /// What this device knows of it, and whether the Host has it like this.
    fn known(&mut self, name: &str) -> Option<(Record, &mut bool)> {
        if let Some(gone) = self.gone.get_mut(name) {
            let (changed, reminder) = (gone.changed, None);
            return Some((Record { changed, reminder }, &mut gone.sent));
        }
        let mut all = self.reminders.iter_mut();
        let reminder = all.find(|reminder| reminder.name == name)?;
        Some((reminder.record(), &mut reminder.sent))
    }
}

pub(crate) struct State {
    pub content: Content,
    /// Both clocks at the same moment, to notice when somebody sets one.
    anchor: (i64, i64),
}

/// All reminders. Clones share them.
#[derive(Clone)]
pub struct Book(Arc<Shared>);

struct Shared {
    path: PathBuf,
    clock: Box<dyn Clock>,
    state: Mutex<State>,
    /// How many he says at once.
    spoken: AtomicUsize,
}

/// A notification scheduled ahead of time on platforms (like iOS) that cannot wake the app at due time.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Planned {
    pub id: u64,
    pub text: String,
    /// Earliest upcoming fire time in milliseconds since 1970, used to prioritize within platform limits.
    pub next_at: i64,
    pub trigger: Trigger,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Trigger {
    /// Fire once at this timestamp (milliseconds since 1970).
    Once { at: i64 },
    /// Repeat every day at local hour:minute.
    Daily { hour: u8, minute: u8 },
    /// Repeat every week on this Apple weekday (1 = Sunday .. 7 = Saturday) at local hour:minute.
    Weekly { weekday: u8, hour: u8, minute: u8 },
}

/// What to say and to show when something is due.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Ring {
    pub spoken: Vec<Spoken>,
    pub shown: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Spoken {
    /// The number of the reminder. None for how many there are besides.
    pub id: Option<u64>,
    pub text: String,
}

/// The books that are open, because there must not be two of the same file.
static ALL: Mutex<Vec<Weak<Shared>>> = Mutex::new(Vec::new());

/// A reminder as the window shows it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Row {
    pub id: u64,
    pub text: String,
    pub time: String,
    /// The days and the time, if it repeats. The time above can be only the one it was put off to.
    pub every: Option<String>,
    /// When it rings next. None if it only waits for an answer.
    pub next: Option<String>,
    /// He has rung, and nobody has answered.
    pub open: bool,
}

impl Book {
    /// The one in this directory, which is [`nexus_module::Context::directory`] of the module, or a new one.
    /// Whoever opens it while it is open in this program gets the same.
    pub fn open(directory: &Path) -> Result<Self, Error> {
        fs::create_dir_all(directory)?;
        let directory = directory.canonicalize()?;
        let mut all = ALL.lock().unwrap_or_else(|error| error.into_inner());
        all.retain(|book| book.strong_count() > 0);
        let mut open = all.iter().filter_map(Weak::upgrade);
        if let Some(found) = open.find(|book| book.path.parent() == Some(&*directory)) {
            return Ok(Self(found));
        }
        let book = Self::with_clock(&directory, Box::new(System))?;
        all.push(Arc::downgrade(&book.0));
        Ok(book)
    }

    /// For a test. The caller sees to it that there is only one.
    pub fn with_clock(directory: &Path, clock: Box<dyn Clock>) -> Result<Self, Error> {
        let path = directory.join("reminders.json");
        let content = read(&path).inspect_err(|error| {
            log::error!("cannot read the reminders in {}: {error}", path.display());
        })?;
        log::info!("{} reminders", content.reminders.len());
        let anchor = (clock.now(), clock.ticks());
        let state = Mutex::new(State { content, anchor });
        let spoken = AtomicUsize::new(SPOKEN);
        Ok(Self(Arc::new(Shared {
            path,
            clock,
            state,
            spoken,
        })))
    }

    /// There is no page with the reminders to send the user to, so he always says all of them.
    pub fn say_all(&self) {
        self.0.spoken.store(usize::MAX, Ordering::Relaxed);
    }

    pub(crate) fn spoken(&self) -> usize {
        self.0.spoken.load(Ordering::Relaxed)
    }

    pub(crate) fn state(&self) -> MutexGuard<'_, State> {
        self.0
            .state
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }

    pub(crate) fn clock(&self) -> &dyn Clock {
        &*self.0.clock
    }

    pub(crate) fn local(&self) -> NaiveDateTime {
        self.clock().local(self.clock().now())
    }

    /// The next time after `from` that the clock on the wall shows this. In the autumn it shows an hour
    /// twice, and only the first one counts, which can be over.
    fn next(&self, time: NaiveTime, from: i64) -> NaiveDateTime {
        let next = when::next(time, self.clock().local(from));
        if self.clock().time(next) > from {
            next
        } else {
            next + Days::new(1)
        }
    }

    /// The next matching weekday that the clock on the wall shows this. Handles autumn DST fold
    /// the same way as [`Self::next`].
    fn next_weekly(&self, days: &[Weekday], time: NaiveTime, from: i64) -> NaiveDateTime {
        let candidate = when::next_weekly(days, time, self.clock().local(from));
        if self.clock().time(candidate) > from {
            candidate
        } else {
            when::next_weekly_after_date(days, time, candidate.date())
        }
    }

    /// If it repeats, go on to the first time after `from`.
    pub(crate) fn advance(&self, when: &mut When, from: i64) {
        match when {
            When::Daily { time, next } => *next = self.next(*time, from),
            When::Weekly { days, time, next } => *next = self.next_weekly(days, *time, from),
            When::After(_) | When::At(_) => {}
        }
    }

    /// Change the reminders and save them. If that fails, nothing changes.
    pub(crate) fn change<T>(&self, change: impl FnOnce(&mut Content) -> T) -> Result<T, Error> {
        let mut state = self.state();
        let mut content = state.content.clone();
        let result = change(&mut content);
        self.save(&content)?;
        state.content = content;
        Ok(result)
    }

    fn save(&self, content: &Content) -> Result<(), Error> {
        write(&self.0.path, content).inspect_err(|error| {
            let path = self.0.path.display();
            log::error!("cannot save the reminders in {path}: {error}");
        })
    }

    /// Go on with what the clocks show now.
    pub(crate) fn look(&self, state: &mut State) {
        let clock = self.clock();
        let (now, ticks) = (clock.now(), clock.ticks());
        let set = (now - state.anchor.0) - (ticks - state.anchor.1);
        let mut changed = false;
        if set.abs() > DRIFT {
            log::info!("the clock of the system was set by {} s", set / 1000);
            state.anchor = (now, ticks);
            // A ten-minute delay stays ten minutes even when the system clock changes.
            for reminder in &mut state.content.reminders {
                // What was set on another device does not depend on this clock.
                let moved = |time: &mut i64| *time += set;
                let mut own = false;
                if let When::After(time) = &mut reminder.when
                    && reminder.mine
                {
                    moved(time);
                    own = true;
                }
                let is_put_off = reminder.again == reminder.later;
                if reminder.mine {
                    own |= reminder.later.is_some();
                    reminder.later.iter_mut().for_each(moved);
                }
                if reminder.mine || !is_put_off {
                    reminder.again.iter_mut().for_each(moved);
                }
                reminder.rung.iter_mut().for_each(moved);
                if own {
                    reminder.touch(now);
                }
            }
            changed = !state.content.reminders.is_empty();
        }
        for reminder in &mut state.content.reminders {
            match &mut reminder.when {
                When::Daily { time, next } if clock.time(*next) - now > DAY => {
                    *next = self.next(*time, now);
                    changed = true;
                }
                When::Weekly { days, time, next }
                    if clock.time(*next) - now
                        > when::max_gap_days(days) * 24 * 3_600_000 + 3 * 3_600_000 =>
                {
                    *next = self.next_weekly(days, *time, now);
                    changed = true;
                }
                _ => {}
            }
            match reminder.due(clock).filter(|due| *due <= now) {
                Some(due) => {
                    reminder.missed.get_or_insert(now - due > LATE);
                }
                None => reminder.missed = None,
            }
        }
        if changed {
            // The error is in the log, and the reminders in memory still count.
            let _ = self.save(&state.content);
        }
    }

    /// The next ones first, and those that nobody has answered before them.
    pub fn list(&self) -> Vec<Row> {
        let clock = self.clock();
        let local = self.local();
        let shown = |time: i64| say::shown(clock.local(time), local);
        let row = |reminder: &Reminder| {
            let (once, every) = match &reminder.when {
                When::Daily { time, .. } => {
                    let time = time.format("%H:%M");
                    (None, Some(tr!("每天 {time}", "every day {time}")))
                }
                When::Weekly { days, time, .. } => (None, Some(say::shown_weekly(days, *time))),
                When::After(time) => (Some(shown(*time)), None),
                When::At(time) => (Some(say::shown(*time, local)), None),
            };
            let again = reminder.again.map(shown);
            Row {
                id: reminder.id,
                text: name(&reminder.text),
                time: again.or(once).or(every.clone()).unwrap_or_default(),
                every,
                next: reminder.due(clock).map(shown),
                open: reminder.open,
            }
        };
        self.sorted().iter().map(row).collect()
    }

    pub(crate) fn sorted(&self) -> Vec<Reminder> {
        let mut all = self.state().content.reminders.clone();
        all.sort_by_key(|reminder| (!reminder.open, reminder.due(self.clock()), reminder.id));
        all
    }

    /// What he has rung for and nobody has answered, for the window.
    pub fn unanswered(&self) -> Vec<String> {
        let state = self.state();
        let open = state.content.reminders.iter().filter(|one| one.open);
        open.map(|reminder| name(&reminder.text)).collect()
    }

    /// When the next one rings, in milliseconds since 1970, for a system that has to wake the program then.
    /// It can be over.
    pub fn due(&self) -> Option<i64> {
        let mut state = self.state();
        // Somebody may have set the clock.
        self.look(&mut state);
        let all = state.content.reminders.iter();
        all.filter_map(|one| one.due(self.clock())).min()
    }

    /// The numbers of those that he has rung for and nobody has answered.
    pub(crate) fn open_ids(&self) -> Vec<u64> {
        let state = self.state();
        let open = state.content.reminders.iter().filter(|one| one.open);
        open.map(|reminder| reminder.id).collect()
    }

    /// Since when he has rung for what a short answer now belongs to. None if that is too long ago.
    pub(crate) fn just_rung(&self) -> Option<i64> {
        let since = self.clock().now() - ANSWER;
        let state = self.state();
        let mut all = state.content.reminders.iter();
        all.any(|one| one.is_open_since(since)).then_some(since)
    }

    pub fn remove(&self, id: u64) -> Result<(), Error> {
        let now = self.clock().now();
        self.change(|content| content.remove(now, |reminder| reminder.id == id))
    }

    /// All upcoming notifications to schedule ahead of time, earliest first, truncated to `limit`.
    pub fn planned(&self, limit: usize) -> Vec<Planned> {
        if limit == 0 {
            return Vec::new();
        }
        let clock = self.clock();
        let mut state = self.state();
        self.look(&mut state);
        let now = clock.now();
        let local = clock.local(now);
        let mut out = Vec::new();

        for reminder in &state.content.reminders {
            let text = name(&reminder.text);
            if let Some(again) = reminder.again {
                let base = again.max(now + 1000);
                let count = if reminder.is_recurring() {
                    1
                } else {
                    RINGS.saturating_sub(reminder.rings).max(1)
                };
                for i in 0..count {
                    let at = base + i64::from(i) * PAUSE;
                    out.push(Planned {
                        id: reminder.id,
                        text: text.clone(),
                        next_at: at,
                        trigger: Trigger::Once { at },
                    });
                }
            }
            match &reminder.when {
                When::After(at) if !reminder.has_rung() => {
                    let base = (*at).max(now + 1000);
                    for i in 0..RINGS {
                        let fire = base + i64::from(i) * PAUSE;
                        out.push(Planned {
                            id: reminder.id,
                            text: text.clone(),
                            next_at: fire,
                            trigger: Trigger::Once { at: fire },
                        });
                    }
                }
                When::At(dt) if !reminder.has_rung() => {
                    let base = clock.time(*dt).max(now + 1000);
                    for i in 0..RINGS {
                        let fire = base + i64::from(i) * PAUSE;
                        out.push(Planned {
                            id: reminder.id,
                            text: text.clone(),
                            next_at: fire,
                            trigger: Trigger::Once { at: fire },
                        });
                    }
                }
                When::Daily { time, next } => {
                    let next_at = clock.time(*next);
                    out.push(Planned {
                        id: reminder.id,
                        text: text.clone(),
                        next_at,
                        trigger: Trigger::Daily {
                            hour: time.hour() as u8,
                            minute: time.minute() as u8,
                        },
                    });
                }
                When::Weekly { days, time, .. } => {
                    for &day in days {
                        let candidate = when::next_weekly(&[day], *time, local);
                        let next_dt = if clock.time(candidate) > now {
                            candidate
                        } else {
                            when::next_weekly_after_date(&[day], *time, candidate.date())
                        };
                        let next_at = clock.time(next_dt);
                        let weekday = (day.num_days_from_sunday() + 1) as u8;
                        out.push(Planned {
                            id: reminder.id,
                            text: text.clone(),
                            next_at,
                            trigger: Trigger::Weekly {
                                weekday,
                                hour: time.hour() as u8,
                                minute: time.minute() as u8,
                            },
                        });
                    }
                }
                _ => {}
            }
        }
        out.sort_by_key(|item| (item.next_at, item.id));
        out.truncate(limit);
        out
    }

    /// The user has noticed everything that he has rung for.
    pub fn settle(&self) -> Result<(), Error> {
        self.settle_since(i64::MIN)
    }

    pub(crate) fn settle_since(&self, since: i64) -> Result<(), Error> {
        let now = self.clock().now();
        self.change(|content| content.settle(since, now))
    }

    /// The user has noticed a notification on a platform that fires without waking the app first.
    pub fn settle_id(&self, id: Option<u64>) -> Result<(), Error> {
        let _ = self.ring();
        let now = self.clock().now();
        self.change(|content| {
            content.settle(i64::MIN, now);
            let Some(id) = id else { return };
            content.remove(now, |one| one.id == id && !one.is_recurring());
            for reminder in &mut content.reminders {
                if reminder.id == id {
                    reminder.answer(now);
                    // It has come a little early.
                    let next = reminder.when.next().map(|next| self.clock().time(next));
                    if let Some(next) = next.filter(|next| *next <= now + PAUSE) {
                        self.advance(&mut reminder.when, next);
                        reminder.done = Some(next.max(now));
                    }
                }
            }
        })
    }

    /// Ring again after this many milliseconds for everything that nobody has answered.
    pub fn snooze(&self, wait: i64) -> Result<(), Error> {
        self.snooze_since(i64::MIN, wait)
    }

    pub(crate) fn snooze_since(&self, since: i64, wait: i64) -> Result<(), Error> {
        let now = self.clock().now();
        self.change(|content| content.put_off(since, now + wait, now))
    }

    /// Snooze from a notification on a platform that fires without waking the app first.
    pub fn snooze_id(&self, id: Option<u64>, wait: i64) -> Result<(), Error> {
        let _ = self.ring();
        let now = self.clock().now();
        let time = now + wait;
        self.change(|content| {
            content.put_off(i64::MIN, time, now);
            for reminder in &mut content.reminders {
                if Some(reminder.id) == id && reminder.again != Some(time) {
                    reminder.put_off(time, now);
                }
            }
        })
    }

    /// What the Host does not have yet, by its key.
    pub(crate) fn unsent(&self) -> Vec<(String, Value)> {
        let state = self.state();
        let Content {
            reminders, gone, ..
        } = &state.content;
        let live = reminders.iter().filter(|one| !one.sent);
        let live = live.map(|one| (&one.name, one.record()));
        let gone = gone.iter().filter(|(_, gone)| !gone.sent);
        let gone = gone.map(|(name, gone)| {
            let (changed, reminder) = (gone.changed, None);
            (name, Record { changed, reminder })
        });
        live.chain(gone)
            .map(|(name, record)| (format!("{}{name}", record::PREFIX), json!(record)))
            .collect()
    }

    /// The keys of those that were over long ago.
    pub(crate) fn expired(&self) -> Vec<String> {
        let old = self.clock().now() - record::KEEP;
        let state = self.state();
        let gone = state.content.gone.iter();
        gone.filter(|(_, gone)| gone.sent && gone.changed < old)
            .map(|(name, _)| format!("{}{name}", record::PREFIX))
            .collect()
    }

    /// The Host tells what it has.
    pub(crate) fn hear(&self, change: &Change) {
        let mut state = self.state();
        self.look(&mut state);
        let content = &mut state.content;
        let before = content.clone();
        let name = |key: &str| key.strip_prefix(record::PREFIX).map(String::from);
        match change {
            Change::All(items) => {
                for (key, value) in items {
                    self.learn(content, key, value);
                }
                // Others have deleted what was over long ago.
                let there: HashSet<_> = items.iter().filter_map(|(key, _)| name(key)).collect();
                let stays = |sent: bool, name: &str| !sent || there.contains(name);
                content.reminders.retain(|one| stays(one.sent, &one.name));
                content.gone.retain(|name, gone| stays(gone.sent, name));
            }
            Change::Put { key, value } => self.learn(content, key, value),
            Change::Deleted { key } => {
                if let Some(name) = name(key) {
                    content
                        .reminders
                        .retain(|one| !one.sent || one.name != name);
                    content.gone.retain(|one, gone| !gone.sent || *one != name);
                }
            }
        }
        if *content != before {
            // The error is in the log, and the Host tells it again after the next start.
            let _ = self.save(content);
        }
    }

    fn learn(&self, content: &mut Content, key: &str, value: &Value) {
        let Some(name) = key.strip_prefix(record::PREFIX) else {
            return;
        };
        let new = match Record::read(value) {
            Ok(new) => new,
            // Perhaps from a later version, so it stays.
            Err(error) => return log::warn!("cannot read {key}: {error}"),
        };
        if let Some((own, sent)) = content.known(name) {
            // If the Host has an older one, it gets this one once more.
            *sent = own == new;
            if *sent || own.is_after(&new) {
                return;
            }
        }
        let changed = new.changed;
        let Some(live) = new.reminder else {
            content.reminders.retain(|one| one.name != name);
            let sent = true;
            content.gone.insert(name.into(), Gone { changed, sent });
            return;
        };
        content.gone.remove(name);
        let now = self.clock().now();
        let place = content.reminders.iter().position(|one| one.name == name);
        let place = place.unwrap_or_else(|| {
            let new = content.reminder(name.into(), String::new(), live.when.clone());
            content.reminders.push(new);
            content.reminders.len() - 1
        });
        let reminder = &mut content.reminders[place];
        (reminder.text, reminder.changed, reminder.sent) = (live.text, changed, true);
        let is_new = reminder.when.next() == Some(NaiveDateTime::default());
        if is_new || reminder.when.without_next() != live.when {
            reminder.set(live.when);
            self.advance(&mut reminder.when, now.max(live.done.unwrap_or(now)));
            reminder.mine = false;
        }
        // The user has answered or put it off elsewhere, perhaps before he rang here for the next time.
        let done = |due: Option<i64>| due.is_some() && due <= live.done;
        let is_put_off = reminder.later != live.later;
        (reminder.later, reminder.done) = (live.later, live.done);
        if is_put_off || done(reminder.since) || !reminder.open {
            reminder.mine &= !is_put_off;
            reminder.settle();
        }
        let next = reminder.when.next().map(|next| self.clock().time(next));
        if let Some(until) = live.done.filter(|_| done(next)) {
            self.advance(&mut reminder.when, until);
        }
        reminder.missed = None;
    }

    /// What the chat model and the short answers of the user can do now.
    pub fn commands(&self) -> Vec<Command> {
        let is_open = !self.open_ids().is_empty();
        tools::all(is_open, self.just_rung().is_some())
    }

    /// Carry out one of the commands of the module. Returns what to tell the user.
    pub fn call(&self, call: &Call) -> Result<String, String> {
        self.look(&mut self.state());
        tools::call(self, call)
    }

    /// What the chat model gets to know.
    pub(crate) fn background(&self) -> String {
        tools::situation(self)
    }

    pub(crate) fn page(&self) -> Page {
        let button = |text, command: &str, arguments| Button {
            text,
            command: command.into(),
            arguments,
        };
        let rows = self.list();
        let is_open = rows.iter().any(|row| row.open);
        let buttons = is_open.then(|| {
            [
                button(tr!("知道了", "Got it"), tools::DISMISS, json!({})),
                button(
                    tr!("5 分钟后再叫", "In 5 minutes"),
                    tools::SNOOZE,
                    json!({"when": "五分钟后"}),
                ),
            ]
        });
        let row = |row: Row| {
            let open = row.open.then(|| tr!("响过了，还没回应", "has rung"));
            let next = row.next.map(|next| match &row.every {
                Some(_) => tr!("下次 {next}", "next {next}"),
                None => next,
            });
            let details = [open, row.every, next];
            let remove = tr!("删除", "Delete");
            nexus_module::Row {
                text: row.text,
                detail: details
                    .into_iter()
                    .flatten()
                    .collect::<Vec<_>>()
                    .join(" · "),
                buttons: vec![button(remove, tools::CANCEL, json!({"id": row.id}))],
            }
        };
        Page {
            title: tr!("提醒", "Reminders"),
            rows: rows.into_iter().map(row).collect(),
            buttons: buttons.into_iter().flatten().collect(),
        }
    }

    /// Whatever is due now. He has rung for it then.
    pub fn ring(&self) -> Option<Ring> {
        self.ring_but(false)
    }

    /// `patient` leaves out what was missed.
    pub(crate) fn ring_but(&self, patient: bool) -> Option<Ring> {
        let clock = self.clock();
        let mut state = self.state();
        self.look(&mut state);
        let now = clock.now();
        let local = clock.local(now);
        let (mut spoken, mut shown) = (Vec::new(), Vec::new());
        for reminder in &mut state.content.reminders {
            let Some(due) = reminder.due(clock).filter(|due| *due <= now) else {
                continue;
            };
            if patient && reminder.missed == Some(true) {
                continue;
            }
            let missed = reminder.missed.take().unwrap_or(false);
            match &mut reminder.when {
                When::Daily { time, next } if clock.time(*next) <= now => {
                    // Another day, so what was left of the last one is over.
                    reminder.rings = 0;
                    *next = self.next(*time, now);
                }
                When::Weekly { days, time, next } if clock.time(*next) <= now => {
                    reminder.rings = 0;
                    *next = self.next_weekly(days, *time, now);
                }
                _ => {}
            }
            let was = clock.local(due);
            if reminder.rings == 0 {
                reminder.since = Some(due);
            }
            spoken.push(Spoken {
                id: Some(reminder.id),
                text: words(reminder, missed.then(|| say::at(was, local))),
            });
            let name = name(&reminder.text);
            shown.push(if missed && reminder.rings == 0 {
                let was = say::shown(was, local);
                tr!("{name}（本来是{was}）", "{name} (was due {was})")
            } else {
                name
            });
            // What was missed is only made up for once.
            reminder.rings = if missed { RINGS } else { reminder.rings + 1 };
            reminder.again = (reminder.rings < RINGS).then_some(now + PAUSE);
            (reminder.rung, reminder.open) = (Some(now), true);
            log::info!(
                "reminder {} rings, time {} of {RINGS}, missed: {missed}",
                reminder.id,
                reminder.rings
            );
        }
        if spoken.is_empty() {
            return None;
        }
        let _ = self.save(&state.content);
        let more = spoken.len().saturating_sub(self.spoken());
        spoken.truncate(self.spoken());
        if more > 0 {
            let more = say::number(more as u32);
            spoken.push(Spoken {
                id: None,
                text: format!("另外还有{more}个，在提醒页里能看到。"),
            });
        }
        Some(Ring {
            spoken,
            shown: shown.join("\n"),
        })
    }
}

/// What to call it in the window.
fn name(text: &str) -> String {
    if text.is_empty() {
        tr!("到点叫你", "Time’s up")
    } else {
        text.into()
    }
}

/// What he says when a reminder is due. `missed` is when it should have been.
fn words(reminder: &Reminder, missed: Option<String>) -> String {
    let text = reminder
        .text
        .trim_end_matches(['。', '！', '？', '.', '!', '?']);
    match (reminder.rings, missed, text) {
        (0, Some(was), "") => format!("你让我{was}叫你，刚才错过了，现在补上。"),
        (0, Some(was), text) => format!("刚才错过了一个提醒，本来是{was}的：{text}。"),
        (0, None, "") => "到点了，你让我这时候叫你。".into(),
        (0, None, text) => format!("到点了，提醒你：{text}。"),
        (_, _, "") => "再叫你一次，到点了。".into(),
        (_, _, text) => format!("再提醒你一次：{text}。"),
    }
}

/// One that is not as expected is put aside, because the Host has the same reminders.
fn read(path: &Path) -> Result<Content, Error> {
    let empty = Content {
        version: VERSION,
        ..Content::default()
    };
    let text = match fs::read(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(empty),
        text => text?,
    };
    // The error of the parser can quote the file.
    let content = serde_json::from_slice::<Content>(&text).ok();
    if let Some(mut content) = content.filter(|content| content.version == VERSION) {
        let mut all = content.reminders.iter_mut();
        if all.all(|one| when::check_days(&mut one.when).is_ok()) {
            return Ok(content);
        }
    }
    let aside = path.with_extension("broken.json");
    fs::rename(path, &aside)?;
    let aside = aside.display();
    log::error!("the copy of the reminders is broken and is now {aside}");
    Ok(empty)
}

/// Put a whole new file in place of the old one, so that there is always a good one.
fn write(path: &Path, content: &Content) -> Result<(), Error> {
    if let Some(directory) = path.parent() {
        fs::create_dir_all(directory)?;
    }
    let temporary = path.with_extension("json.new");
    let mut options = fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options.open(&temporary)?;
    file.write_all(&serde_json::to_vec_pretty(content)?)?;
    file.sync_all()?;
    drop(file);
    fs::rename(&temporary, path)?;
    Ok(())
}
