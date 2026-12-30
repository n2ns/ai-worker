//! Carries out tasks with Claude Code, a command line program. Every task is a new
//! conversation.
//!
//! In its permission mode `auto`, it goes on by itself, and a check of its own refuses what is dangerous
//! and was not part of the task.

use crate::{
    channel::{self, Channel, Finish},
    claude_helper,
    local::{self, Call, Process},
};
use nexus_core::{Cancel, Contact, Error, NotBegun, SPEECH, Worker, name::Name, with_words};
use nexus_language::tr;
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    io::{BufRead, BufReader, Read, Write},
    path::PathBuf,
    process::ChildStdin,
    sync::{
        Arc, Mutex,
        mpsc::{Receiver, RecvTimeoutError, Sender, channel},
    },
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

/// How often to look for a cancellation.
const STEP: Duration = Duration::from_millis(50);
/// How long the last output may take to arrive after the program has ended.
const GRACE: Duration = Duration::from_secs(5);
/// How long it may take to look at its tools before it gets the task without them.
const PATIENCE: Duration = Duration::from_secs(20);
/// How long it may go on after its result, for example with what the hooks of the user want.
const REST: Duration = Duration::from_secs(600);
/// How long it may wait in silence for what it does in the background. A long build is done by then, and
/// a server that it has started never ends.
#[cfg(not(test))]
const BACKGROUND: Duration = Duration::from_secs(30 * 60);
#[cfg(test)]
const BACKGROUND: Duration = Duration::from_secs(3);
/// How much of what a tool returns is for the record of the task.
const NOTE: usize = 2000;

/// Tell the user again and again after this much silence.
const SILENCE: Duration = Duration::from_secs(3 * 60);

pub struct ClaudeCode {
    pub folder: PathBuf,
    pub program: String,
    /// Empty for the usual one. A change counts from the next task on.
    pub model: Arc<Mutex<String>>,
    /// What the user calls Mr Six.
    pub him: Name,
}

impl ClaudeCode {
    fn start(&self) -> Result<Process, Error> {
        #[rustfmt::skip]
        let mut arguments = vec![
            "-p", "--input-format", "stream-json", "--output-format", "stream-json", "--verbose",
            // So that it shows which messages it has seen.
            "--replay-user-messages",
            "--permission-mode", "auto",
        ];
        let more = claude_helper::arguments(&self.him);
        arguments.extend(more.iter().map(String::as_str));
        let model = self.model.lock().unwrap().clone();
        if !model.is_empty() {
            log::info!("the worker uses the model {model}");
            arguments.extend(["--model", &model]);
        }
        let call = Call {
            program: &self.program,
            arguments: &arguments,
            // Otherwise the MCP servers of the user can still be missing when it begins.
            variables: &[("MCP_CONNECTION_NONBLOCKING", "0")],
        };
        local::start(&self.folder, &call)
    }
}

impl Worker for ClaudeCode {
    fn run(&self, task: &str, cancel: &Cancel, contact: &mut dyn Contact) -> Result<String, Error> {
        let begin = Instant::now();
        log::info!("a task of {} characters begins", task.chars().count());
        let result = self.work(&with_words(task, contact.heard()), cancel, contact);
        let time = begin.elapsed().as_secs_f32();
        match &result {
            Ok(text) => {
                let count = text.chars().count();
                log::info!("the task is done after {time:.1} s, with {count} characters to tell");
            }
            Err(_) if cancel.cancelled() => log::info!("the task is cancelled after {time:.1} s"),
            Err(_) => log::warn!("the task has failed after {time:.1} s"),
        }
        result
    }
}

impl ClaudeCode {
    fn work(
        &self,
        task: &str,
        cancel: &Cancel,
        contact: &mut dyn Contact,
    ) -> Result<String, Error> {
        if cancel.cancelled() {
            return Err("cancelled".into());
        }
        // From here on, every way out ends the program if it still runs.
        let mut program = self
            .start()
            .inspect_err(|error| log::warn!("cannot start {}: {error}", self.program))
            .map_err(|error| NotBegun(error.to_string()))?;
        let child = program.child();
        let mut talk = Talk::new(child.stdin.take());
        let mut desk = Channel::default();
        // It gets its task once it has the tools to answer.
        let mut waiting = true;
        talk.send(Channel::hello());
        let (sender, lines) = channel();
        let output = read_lines(child.stdout.take().ok_or("no output")?);
        thread::spawn(move || {
            for line in output {
                if sender.send(line).is_err() {
                    break;
                }
            }
        });
        let errors = read_lines(child.stderr.take().ok_or("no errors")?);
        let (sender, complaint) = channel();
        thread::spawn(move || {
            // The last line names the reason.
            let _ = sender.send(errors.last());
        });

        let mut ended = None::<Instant>;
        let mut said = String::new();
        let mut watch = Watch::new();
        // What it told at the end of its work, before it got something else to do, and when.
        let mut done = None::<(Result<String, Error>, Instant)>;
        // The result of the task, if it then got something else to do.
        let mut main = None::<String>;
        // What it told before the user added something. Unless it goes on with that, this is the result.
        let mut early = None::<Finish>;
        // What it told when it began to wait for what it does in the background, and when.
        let mut waits = None::<(String, Instant)>;
        // What it did while the user has a question to answer.
        let mut unnoted = Vec::<String>::new();
        // Since when it has told its result, with nothing left to read.
        let mut told = None::<Instant>;
        loop {
            if cancel.cancelled() {
                return Err("cancelled".into());
            }
            if waiting && (desk.ready || watch.begin.elapsed() > PATIENCE) {
                waiting = false;
                talk.say_initial(task);
            }
            if !waiting && let Some(text) = contact.added() {
                let count = text.chars().count();
                log::info!("Claude Code gets {count} characters that the user adds");
                early = hand_on(&text, &mut talk, &mut desk, contact).or(early);
            }
            // It begins at once with what it has not seen.
            if done
                .as_ref()
                .is_some_and(|(_, since)| since.elapsed() > GRACE)
            {
                log::warn!(
                    "Claude Code does not go on within {} s with what the user has added, {} additions are left",
                    GRACE.as_secs(),
                    talk.added_unseen
                );
                break;
            }
            if desk.finish.is_none() || talk.added_unseen > 0 {
                told = None;
            } else if told.get_or_insert_with(Instant::now).elapsed() > GRACE
                && let Some(finish) = desk.finish.take()
            {
                log::info!("Claude Code has told its result and still goes on");
                thread::spawn(move || rest(program, &lines, Some(talk), desk));
                return tell(finish, &watch, contact);
            }
            if let Some((text, _)) =
                waits.take_if(|(_, since)| !desk.asks() && since.elapsed() > BACKGROUND)
            {
                log::warn!(
                    "Claude Code still does {} things in the background, but its last result counts",
                    watch.background
                );
                thread::spawn(move || rest(program, &lines, None, desk));
                let left = tr!(
                    "（它在后台开的程序一直没结束，不等了，会一起关掉。）",
                    " (Something that it runs in the background does not end. It is closed now.)"
                );
                return Ok(text + &left);
            }
            if desk.asks() {
                // The silence is that of the user.
                watch.moved = Instant::now();
            } else {
                unnoted.drain(..).for_each(|text| contact.note(text));
            }
            watch.remind(contact);
            let line = match lines.recv_timeout(STEP) {
                Ok(line) => line,
                // Something that it has started may keep the output open.
                Err(RecvTimeoutError::Timeout) if ended.is_none_or(|end| end.elapsed() < GRACE) => {
                    // Its last lines may still be on their way.
                    if ended.is_none() && program.child().try_wait()?.is_some() {
                        ended = Some(Instant::now());
                    }
                    continue;
                }
                Err(_) => break,
            };
            let Ok(message) = serde_json::from_str::<Value>(&line) else {
                let count = line.chars().count();
                log::warn!("Claude Code wrote a line of {count} characters that is no message");
                continue;
            };
            if desk.take(&message, contact, &mut |reply| talk.send(reply)) {
                watch.moved = Instant::now();
                continue;
            }
            if message["type"] == "result" {
                let mut result = watch.result(&message);
                unnoted.push(used(&message));
                unnoted.drain(..).for_each(|text| contact.note(text));
                let unseen = early.take().filter(|_| talk.added_unseen > 0);
                let finish = desk.finish.take().or(unseen);
                if let Some(text) = contact.added() {
                    hand_on(&text, &mut talk, &mut desk, contact);
                }
                // What it says after that is for nobody.
                if let Some(finish) = finish {
                    result = tell(finish, &watch, contact);
                } else if let Err(error) = &result
                    && let Some(main) = main.take()
                {
                    // It is not to be done again because of what came later.
                    result = Ok(main + &not_added(&error.to_string()));
                } else if watch.background > 0 && result.is_ok() {
                    // It gets a new turn once they are done.
                    log::info!(
                        "Claude Code waits for {} background tasks",
                        watch.background
                    );
                    waits = result.ok().map(|text| (text, Instant::now()));
                    continue;
                }
                if talk.added_unseen == 0 {
                    // It ends by itself once there is nothing more to read.
                    // The hooks at the end can take their time.
                    thread::spawn(move || rest(program, &lines, None, desk));
                    return result;
                }
                log::info!("Claude Code goes on with what the user has added");
                done = Some((result, Instant::now()));
                continue;
            }
            if goes_on(&message) {
                waits = None;
                if let Some((Ok(text), _)) = done.take() {
                    contact.progress(text.clone());
                    main = Some(text);
                }
            }
            talk.see(&message);
            watch.see(&message);
            if let Some((tool, text)) = report(&message, &mut said) {
                watch.last.clone_from(&text);
                // The last progress is the question, as long as it waits for the user.
                if !desk.asks() {
                    contact.tool_step(tool);
                    contact.progress(text);
                }
            }
            // Each note could make him ask again.
            if desk.asks() {
                unnoted.extend(notes(&message));
            } else {
                notes(&message).for_each(|text| contact.note(text));
            }
        }
        unnoted.drain(..).for_each(|text| contact.note(text));
        // It can end without the message that it is done.
        let finish = desk.finish.take().or(early);
        let finish = finish.map(|finish| tell(finish, &watch, contact));
        if let Some(result) = finish.or(done.map(|(result, _)| result)) {
            let unseen = talk.added_unseen;
            drop(talk);
            program.finish();
            if unseen == 0 {
                return result;
            }
            let late = tr!(
                "（后来补充的没赶上，还没做。）",
                " (What was added later came too late and is not done.)"
            );
            return result.map(|text| text + &late);
        }
        let reason = complaint.recv_timeout(10 * STEP).ok().flatten();
        let reason = reason.unwrap_or_default();
        let end = Instant::now();
        while program.child().try_wait()?.is_none() && end.elapsed() < 20 * STEP {
            thread::sleep(STEP);
        }
        let status = program.child().try_wait()?;
        let status = status.map_or("without an end".into(), |status| status.to_string());
        log::warn!(
            "Claude Code ended before it was done: {status}, after {} steps, {}, its last error is {:?} and it leaves a complaint of {} characters",
            watch.steps,
            watch.now(),
            watch.error,
            reason.chars().count()
        );
        log::warn!(target: SPEECH, "Claude Code complains: {reason}");
        let reason = tr!(
            "Claude Code 没做完就退出了。{reason}",
            "Claude Code ended before it was done. {reason}"
        );
        match main {
            Some(main) => Ok(main + &not_added(&reason)),
            None => Err(watch.failure(reason)),
        }
    }
}

/// Its lines until the end. What a command has written in another encoding must not end them, so that only
/// becomes signs for something unknown.
fn read_lines(output: impl Read) -> impl Iterator<Item = String> {
    let lines = BufReader::new(output).split(b'\n').map_while(Result::ok);
    lines.map(|line| {
        let line = line.strip_suffix(b"\r").unwrap_or(&line);
        String::from_utf8_lossy(line).into_owned()
    })
}

/// What follows the result of the task if only what the user added later has failed.
pub fn not_added(reason: &str) -> String {
    tr!(
        "（后来补充的没做成：{reason}）",
        " (What was added later failed: {reason})"
    )
}

fn tell(finish: Finish, watch: &Watch, contact: &mut dyn Contact) -> Result<String, Error> {
    let Finish { done, say, details } = finish;
    if !details.is_empty() {
        contact.details(details);
    }
    if done {
        Ok(say)
    } else {
        Err(watch.failure(say))
    }
}

/// Let Claude Code come to its end after the user has got the result.
fn rest(mut program: Process, lines: &Receiver<String>, talk: Option<Talk>, mut desk: Channel) {
    struct Nobody;
    impl Contact for Nobody {
        fn progress(&mut self, _: String) {}
    }
    let begin = Instant::now();
    // Without its input, it ends by itself.
    let mut talk = talk;
    // It can have asked before the result.
    if let Some(talk) = &talk {
        desk.close(&mut |value| talk.send(value));
    }
    while begin.elapsed() < REST && matches!(program.child().try_wait(), Ok(None)) {
        let line = match lines.recv_timeout(STEP) {
            Ok(line) => line,
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => break,
        };
        let Ok(message) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        if message["type"] == "result" {
            talk = None;
        } else if let Some(talk) = &talk {
            let mut reply = |value| talk.send(value);
            desk.take(&message, &mut Nobody, &mut reply);
            desk.close(&mut reply);
        }
    }
    drop(talk);
    program.finish();
    drop(program);
    let time = begin.elapsed().as_secs_f32();
    log::info!("Claude Code ended {time:.1} s after its result");
}

/// What the user has said is the answer to a question, or something new. The result has to tell about that
/// too, so this returns the one that does not count any more.
fn hand_on(
    text: &str,
    talk: &mut Talk,
    channel: &mut Channel,
    contact: &mut dyn Contact,
) -> Option<Finish> {
    if channel.answer(text, contact, &mut |reply| talk.send(reply)) {
        return None;
    }
    talk.say(text);
    channel.finish.take()
}

/// What the task has used, for its record.
fn used(message: &Value) -> String {
    let count = |name: &str| message["usage"][name].as_u64().unwrap_or_default();
    let read = count("input_tokens")
        + count("cache_creation_input_tokens")
        + count("cache_read_input_tokens");
    let written = count("output_tokens");
    // The total is that of the whole conversation.
    let models = message["model_usage_since_last_result"].as_object();
    let costs = models.map(|models| {
        models
            .values()
            .filter_map(|it| it["costUSD"].as_f64())
            .sum()
    });
    let cost: f64 = costs
        .or(message["total_cost_usd"].as_f64())
        .unwrap_or_default();
    tr!(
        "用量：读 {read}、写 {written} 个 token，按 API 价格约 {cost:.2} 美元",
        "Used: {read} tokens read, {written} written, about ${cost:.2} at API prices"
    )
}

/// Whether this shows that it works, and does not only tell something about itself.
fn goes_on(message: &Value) -> bool {
    match message["type"].as_str() {
        Some("assistant" | "user") => true,
        Some("system") => message["subtype"] == "init" || message["subtype"] == "api_retry",
        _ => false,
    }
}

/// What it is told while it works. It reads this between two steps.
struct Talk {
    lines: Sender<Value>,
    /// Whether the initial task prompt has been replayed.
    initial_seen: bool,
    /// How many follow-up additions from the user it has not seen yet.
    added_unseen: usize,
}

impl Talk {
    fn new(input: Option<ChildStdin>) -> Self {
        let (lines, received) = channel::<Value>();
        // It may take its time to read, and must stay easy to cancel meanwhile.
        thread::spawn(move || {
            let Some(mut input) = input else { return };
            for line in received {
                // If it has ended already, its output tells why.
                if writeln!(input, "{line}").is_err() {
                    break;
                }
            }
        });
        Self {
            lines,
            initial_seen: false,
            added_unseen: 0,
        }
    }

    fn send(&self, message: Value) {
        let _ = self.lines.send(message);
    }

    fn say_initial(&mut self, text: &str) {
        let message = json!({"type": "user", "message": {"role": "user", "content": text}});
        let _ = self.lines.send(message);
    }

    fn say(&mut self, text: &str) {
        let message = json!({"type": "user", "message": {"role": "user", "content": text}});
        let _ = self.lines.send(message);
        self.added_unseen += 1;
    }

    /// It repeats each message once it has it.
    fn see(&mut self, message: &Value) {
        if message["type"] == "user" && message["isReplay"] == true {
            if !self.initial_seen {
                self.initial_seen = true;
            } else {
                self.added_unseen = self.added_unseen.saturating_sub(1);
            }
        }
    }
}

/// Notices why a job does not get on.
struct Watch {
    /// When the program last said something, and how often the user has been told of the silence.
    moved: Instant,
    told: u32,
    /// What it did then.
    last: String,
    /// The kind of the last error, as Claude Code names it.
    error: String,
    /// The allowance is used up until this time, in seconds since 1970.
    limit: Option<u64>,
    begin: Instant,
    /// When the model began to think about its next step.
    asked: Instant,
    /// How many steps there have been, and those that still run: their number, tool and start.
    steps: u32,
    /// How many commands and subagents run in the background now.
    background: usize,
    open: HashMap<String, (u32, String, Instant)>,
}

/// So that the log tells what it was doing when it was cancelled or failed.
impl Drop for Watch {
    fn drop(&mut self) {
        for (number, tool, start) in self.open.values() {
            let time = start.elapsed().as_secs_f32();
            log::warn!("step {number}: {tool} has not ended after {time:.1} s");
        }
    }
}

impl Watch {
    fn new() -> Self {
        Self {
            moved: Instant::now(),
            told: 0,
            last: String::new(),
            error: String::new(),
            limit: None,
            begin: Instant::now(),
            asked: Instant::now(),
            steps: 0,
            background: 0,
            open: HashMap::new(),
        }
    }

    /// Write down how long each step takes, without what it does.
    fn time(&mut self, message: &Value) {
        let content = message["message"]["content"].as_array();
        for block in content.into_iter().flatten() {
            if block["type"] == "tool_use" {
                let tool = block["name"].as_str().unwrap_or_default();
                if channel::only_tells(tool) {
                    continue;
                }
                self.steps += 1;
                let number = self.steps;
                let time = self.asked.elapsed().as_secs_f32();
                log::debug!("step {number}: {tool} begins, {time:.1} s after the last one");
                let id = block["id"].as_str().unwrap_or_default();
                let step = (number, tool.into(), Instant::now());
                self.open.insert(id.into(), step);
            } else if block["type"] == "tool_result" {
                self.asked = Instant::now();
                let id = block["tool_use_id"].as_str().unwrap_or_default();
                let Some((number, tool, start)) = self.open.remove(id) else {
                    continue;
                };
                let time = start.elapsed().as_secs_f32();
                if block["is_error"] == true {
                    log::warn!("step {number}: {tool} failed after {time:.1} s");
                } else {
                    log::info!("step {number}: {tool} took {time:.1} s");
                }
            }
        }
    }

    /// For the log: what it does at this moment.
    fn now(&self) -> String {
        let open = self.open.values().map(|(number, tool, start)| {
            let time = start.elapsed().as_secs_f32();
            format!("step {number} runs {tool} for {time:.0} s")
        });
        let open: Vec<_> = open.collect();
        if open.is_empty() {
            let time = self.asked.elapsed().as_secs_f32();
            format!("waiting for the model for {time:.0} s")
        } else {
            open.join(", ")
        }
    }

    /// A long command is silent too, so this only tells, and ends nothing.
    fn remind(&mut self, contact: &mut dyn Contact) {
        let times = (self.moved.elapsed().as_secs() / SILENCE.as_secs()) as u32;
        if times > self.told {
            let minutes = u64::from(times) * SILENCE.as_secs() / 60;
            let last = &self.last;
            log::warn!(
                "nothing new from Claude Code for {minutes} minutes, {}",
                self.now()
            );
            contact.still(tr!(
                "{last}（已经 {minutes} 分钟没有新消息）",
                "{last} (nothing new for {minutes} minutes)"
            ));
        }
        self.told = times;
    }

    fn see(&mut self, message: &Value) {
        self.moved = Instant::now();
        self.time(message);
        match message["type"].as_str() {
            Some("assistant") => {
                self.error = message["error"].as_str().unwrap_or_default().into();
            }
            Some("rate_limit_event") => {
                let info = &message["rate_limit_info"];
                self.limit = (info["status"] == "rejected")
                    .then(|| info["resetsAt"].as_u64().unwrap_or_default());
                if let Some(end) = self.limit {
                    log::warn!(
                        "the allowance {} of Claude Code is used up, {}",
                        word(&info["rateLimitType"]),
                        back_in(end)
                    );
                }
            }
            Some("system") if message["subtype"] == "init" => {
                log::info!(
                    "Claude Code {} is ready after {:.1} s, with the model {}",
                    word(&message["claude_code_version"]),
                    self.begin.elapsed().as_secs_f32(),
                    word(&message["model"])
                );
                // Without this mode, it refuses everything that it would have to ask for.
                if message["permissionMode"] != "auto" {
                    let mode = word(&message["permissionMode"]);
                    log::warn!("Claude Code works in the mode {mode}");
                }
            }
            Some("system") if message["subtype"] == "background_tasks_changed" => {
                let tasks = message["tasks"].as_array().into_iter().flatten();
                // The others only watch something, and may never end.
                self.background = tasks.filter(|task| task["ambient"] != true).count();
            }
            Some("system") if message["subtype"] == "api_retry" => {
                log::warn!(
                    "Claude Code asks its service again in {} ms, try {} of {}: {} {}",
                    message["retry_delay_ms"],
                    message["attempt"],
                    message["max_retries"],
                    word(&message["error"]),
                    message["error_status"]
                );
            }
            _ => {}
        }
    }

    /// Before its first step, it has changed nothing, so that somebody else can do the task.
    fn failure(&self, reason: String) -> Error {
        if self.steps == 0 {
            return Box::new(NotBegun(reason));
        }
        reason.into()
    }

    fn result(&self, message: &Value) -> Result<String, Error> {
        let seconds = |name: &str| message[name].as_f64().unwrap_or_default() / 1000.0;
        log::info!(
            "Claude Code ends after {:.1} s, {:.1} s of them for the model, and {} steps",
            seconds("duration_ms"),
            seconds("duration_api_ms"),
            self.steps
        );
        let denials = message["permission_denials"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default();
        for refused in denials {
            log::warn!(
                "Claude Code was not allowed to use {}",
                word(&refused["tool_name"])
            );
        }
        let text = message["result"].as_str().unwrap_or_default();
        if message["is_error"] == false && message["subtype"] == "success" {
            return Ok(text.into());
        }
        let reason = if text.is_empty() {
            format!("{} {}", message["subtype"], message["errors"])
        } else {
            text.into()
        };
        // The reason can be about the task, so it is not for the log file.
        let kind = match self.error.as_str() {
            "" => word(&message["subtype"]),
            error => error,
        };
        log::warn!(
            "Claude Code failed: {kind}, after {} steps and {} refusals, allowance: {}",
            self.steps,
            denials.len(),
            self.limit.map_or("not used up".into(), back_in)
        );
        log::warn!(target: SPEECH, "Claude Code failed: {reason}");
        let known = match self.error.as_str() {
            "rate_limit" | "billing_error" => match self.limit {
                Some(end) => used_up(end),
                None => tr!(
                    "Claude Code 的额度用完了，或者用得太频繁。",
                    "The allowance of Claude Code is used up, or it was used too often."
                ),
            },
            "authentication_failed" => tr!(
                "Claude Code 没有登录。请在它那台电脑上运行 claude 登录。",
                "Claude Code is not signed in. Run claude on its computer to sign in."
            ),
            "model_not_found" => tr!(
                "Claude Code 用不了选的模型，请在“设置 → 模型 → Claude Code”里换一个。",
                "Claude Code cannot use the chosen model. Choose another one under Settings → Models → Claude Code."
            ),
            _ => reason,
        };
        Err(self.failure(known))
    }
}

fn word(value: &Value) -> &str {
    value.as_str().unwrap_or("(unknown)")
}

/// How many minutes from now this time is, in seconds since 1970.
fn minutes_until(end: u64) -> u64 {
    let now = SystemTime::now().duration_since(UNIX_EPOCH);
    end.saturating_sub(now.unwrap_or_default().as_secs())
        .div_ceil(60)
}

/// For the log.
fn back_in(end: u64) -> String {
    match end {
        0 => "nobody knows until when".into(),
        end => format!("back in {} minutes", minutes_until(end)),
    }
}

/// The clock of another computer may show another hour, so tell how long it takes.
fn used_up(end: u64) -> String {
    let minutes = minutes_until(end);
    if minutes == 0 {
        return tr!(
            "Claude Code 的额度用完了。",
            "The allowance of Claude Code is used up."
        );
    }
    let time = match (minutes / 60, minutes) {
        (0, minutes) => tr!("{minutes} 分钟", "{minutes} minutes"),
        (hours @ 1..48, _) => tr!("{hours} 小时", "{hours} hours"),
        (hours, _) => {
            let days = hours / 24;
            tr!("{days} 天", "{days} days")
        }
    };
    tr!(
        "Claude Code 的额度用完了，大约 {time}后恢复。",
        "The allowance of Claude Code is used up. It is back in about {time}."
    )
}

/// Tell what it does next. `said` waits until then, because the last text is the result.
fn report<'a>(message: &'a Value, said: &mut String) -> Option<(&'a str, String)> {
    if message["type"] != "assistant" {
        return None;
    }
    let mut next = None;
    for block in message["message"]["content"]
        .as_array()
        .into_iter()
        .flatten()
    {
        if let Some(text) = block["text"].as_str() {
            *said = text.into();
        } else if block["type"] == "tool_use" {
            let tool = block["name"].as_str().unwrap_or_default();
            let text = std::mem::take(said);
            // The user gets what is in it.
            if channel::is_own(tool) {
                continue;
            }
            let detail = if text.trim().is_empty() {
                describe(tool, &block["input"])
            } else {
                text
            };
            next = Some((tool, detail));
        }
    }
    next
}

/// What is only for the record of the task: what each tool is told and what it returns.
fn notes(message: &Value) -> impl Iterator<Item = String> {
    let content = message["message"]["content"].as_array();
    content.into_iter().flatten().filter_map(|block| {
        if block["name"].as_str().is_some_and(channel::is_own) {
            return None;
        }
        let text = match block["type"].as_str()? {
            "tool_use" => describe(block["name"].as_str()?, &block["input"]),
            "tool_result" => match &block["content"] {
                Value::String(text) => text.clone(),
                parts => {
                    let texts = parts.as_array()?.iter();
                    let texts: Vec<_> = texts.filter_map(|part| part["text"].as_str()).collect();
                    texts.join("\n")
                }
            },
            _ => return None,
        };
        let text = text.trim();
        let end = text
            .char_indices()
            .nth(NOTE)
            .map_or(text.len(), |(end, _)| end);
        (!text.is_empty()).then(|| text[..end].to_owned())
    })
}

/// What a tool is about to do.
fn describe(tool: &str, input: &Value) -> String {
    let field = |name| input[name].as_str().unwrap_or_default();
    let file = field("file_path");
    match tool {
        "Bash" | "PowerShell" => {
            let command = field("command");
            tr!("运行命令 {command}", "Run the command {command}")
        }
        "Write" => tr!("写入文件 {file}", "Write the file {file}"),
        "Edit" => tr!("修改文件 {file}", "Change the file {file}"),
        "Read" => tr!("读取文件 {file}", "Read the file {file}"),
        "WebFetch" => {
            let url = field("url");
            tr!("打开网页 {url}", "Open the page {url}")
        }
        "WebSearch" => {
            let query = field("query");
            tr!("上网搜索 {query}", "Search the web for {query}")
        }
        _ => tr!("使用工具 {tool} {input}", "Use the tool {tool} {input}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[cfg(unix)]
    use std::{env, fs, path::PathBuf};

    /// Remembers what it was told.
    #[derive(Default)]
    struct User(Vec<String>, Vec<String>, Vec<&'static str>);

    impl Contact for User {
        fn progress(&mut self, text: String) {
            self.0.push(text);
        }
        fn note(&mut self, text: String) {
            self.1.push(text);
        }
        fn added(&mut self) -> Option<String> {
            // Only once it has begun.
            (!self.0.is_empty())
                .then(|| self.2.pop())
                .flatten()
                .map(Into::into)
        }
    }

    #[cfg(unix)]
    fn temporary(name: &str) -> PathBuf {
        let name = format!("nexus-{name}-{}", std::process::id());
        let directory = env::temp_dir().join(name);
        fs::create_dir_all(&directory).unwrap();
        directory
    }

    /// A script in place of Claude Code.
    #[cfg(unix)]
    fn script(name: &str, text: &str) -> (ClaudeCode, PathBuf) {
        use std::os::unix::fs::PermissionsExt;
        let directory = temporary(name);
        let program = directory.join("claude");
        // Another process writes it. A program that another test starts meanwhile would otherwise keep
        // the open file for a moment, and then the script cannot run ("Text file busy").
        let written = std::process::Command::new("sh")
            .args([
                "-c",
                r#"printf '#!/bin/sh\n[ "$1" = checked ] && exit\n%s\n' "$1" > "$0""#,
            ])
            .args([program.as_os_str(), text.as_ref()])
            .status();
        assert!(written.unwrap().success());
        fs::set_permissions(&program, fs::Permissions::from_mode(0o700)).unwrap();
        // macOS checks a new program when it first runs, one after the other, which can take many
        // seconds. That must not count as the time of a test.
        let checked = std::process::Command::new(&program).arg("checked").status();
        assert!(checked.unwrap().success());
        let worker = ClaudeCode {
            folder: directory.clone(),
            program: program.to_str().unwrap().into(),
            model: Arc::default(),
            him: Name::default(),
        };
        (worker, directory)
    }

    #[cfg(unix)]
    #[test]
    fn reports_steps_and_the_result() {
        let (worker, directory) = with_tools(
            "result",
            r#"task=${task#*'"content":"'}; task=${task%%'"'*}
echo '{"type":"assistant","message":{"content":[{"type":"text","text":"First"}]}}'
echo '{"type":"assistant","message":{"content":[{"type":"tool_use","name":"Bash","input":{"command":"ls"}}]}}'
echo '{"type":"assistant","message":{"content":[{"type":"tool_use","name":"Bash","input":{"command":"pwd"}}]}}'
echo '{"type":"user","message":{"content":[{"type":"tool_result","content":[{"type":"text","text":"/tmp"}]}]}}'
echo '{"type":"assistant","message":{"content":[{"type":"text","text":"Done"}]}}'
echo "{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"result\":\"Done $task\"}""#,
        );
        let mut user = User::default();
        let result = worker.run("it", &Cancel::default(), &mut user);
        assert_eq!(result.unwrap(), "Done it");
        assert_eq!(user.0, ["First", "运行命令 pwd"]);
        assert_eq!(user.1[..3], ["运行命令 ls", "运行命令 pwd", "/tmp"]);
        fs::remove_dir_all(directory).unwrap();

        // Its last lines arrive late, as on a busy computer.
        let (worker, directory) = with_tools(
            "late",
            r#"(sleep 0.5; echo '{"type":"result","subtype":"success","is_error":false,"result":"Late"}') &"#,
        );
        let result = worker.run("it", &Cancel::default(), &mut user);
        assert_eq!(result.unwrap(), "Late");
        fs::remove_dir_all(directory).unwrap();

        // Keep the surrounding text when a command emits a Chinese character encoded in GBK.
        let (worker, directory) = with_tools(
            "encoding",
            r#"printf '{"type":"user","message":{"content":[{"type":"tool_result","content":"a \326\320 b"}]}}\n'
printf '\326\320\n'
echo '{"type":"result","subtype":"success","is_error":false,"result":"Whole"}'"#,
        );
        let mut user = User::default();
        let result = worker.run("it", &Cancel::default(), &mut user);
        assert_eq!(result.unwrap(), "Whole");
        assert_eq!(user.1[0], "a \u{fffd}\u{fffd} b");
        fs::remove_dir_all(directory).unwrap();

        let (worker, directory) = script(
            "failure",
            "printf '\\326\\320\\n' >&2; echo 'not possible' >&2; exit 1",
        );
        let error = worker.run("it", &Cancel::default(), &mut user).unwrap_err();
        assert!(error.to_string().ends_with("not possible"), "{error}");
        assert!(error.is::<NotBegun>());
        fs::remove_dir_all(directory).unwrap();
    }

    /// The first addition comes while it works, and the second one just before its result.
    #[cfg(unix)]
    #[test]
    fn goes_on_with_what_the_user_adds() {
        let (worker, directory) = with_tools(
            "added",
            r#"seen='{"type":"user","isReplay":true}'
step='{"type":"assistant","message":{"content":[{"type":"tool_use","name":"Read","input":{"file_path":"x"}}]}}'
echo "$step"
read -r b; echo "$seen"; echo "$b" >>got
read -r c; result first
sleep 0.3; echo "$seen"; echo "$c" >>got; result everything"#,
        );
        let mut user = User(Vec::new(), Vec::new(), vec!["and \"blue\"", "make it red"]);
        let result = worker.run("it", &Cancel::default(), &mut user);
        assert_eq!(result.unwrap(), "everything");
        assert_eq!(user.0, ["读取文件 x", "first"]);
        let got = fs::read_to_string(directory.join("got")).unwrap();
        assert!(
            got.contains("make it red") && got.contains(r#"and \"blue\""#),
            "{got}"
        );
        fs::remove_dir_all(directory).unwrap();

        // One that ends without having seen it.
        let (worker, directory) = with_tools(
            "missed",
            r#"echo '{"type":"assistant","message":{"content":[{"type":"tool_use","name":"Read","input":{"file_path":"x"}}]}}'
read -r b; echo '{"type":"result","subtype":"success","is_error":false,"result":"first"}'"#,
        );
        let mut user = User(Vec::new(), Vec::new(), vec!["more"]);
        let result = worker.run("it", &Cancel::default(), &mut user).unwrap();
        assert!(
            result.starts_with("first（") && result.contains("没赶上"),
            "{result}"
        );
        fs::remove_dir_all(directory).unwrap();
    }

    /// The user adds something once the result is there already.
    #[cfg(unix)]
    #[test]
    fn what_is_added_late_does_not_take_the_result_away() {
        // It never sees the addition, which comes with the end of its turn or just before.
        for wait in ["read -r end", "read -r end; read -r more"] {
            let (worker, directory) = with_tools(
                "late-added",
                &format!(
                    r#"tool report '{{"text":"working"}}'; read -r shown
tool finish '{{"done":true,"say":"ready","details":"changed x"}}'; {wait}
result ""; cat >/dev/null"#
                ),
            );
            let mut slow = Slow(User(Vec::new(), Vec::new(), vec!["more"]));
            let result = if wait.contains("more") {
                worker.run("it", &Cancel::default(), &mut AfterFinish(&mut slow, None))
            } else {
                worker.run("it", &Cancel::default(), &mut slow)
            };
            let result = result.unwrap();
            assert!(
                result.starts_with("ready（") && result.contains("没赶上"),
                "{wait}: {result}"
            );
            assert!(slow.0.1.contains(&"changed x".into()), "{:?}", slow.0.1);
            assert!(!slow.0.0.contains(&String::new()), "{:?}", slow.0.0);
            fs::remove_dir_all(directory).unwrap();
        }

        // What it has done counts, even if it fails with the rest.
        for end in [
            r#"echo '{"type":"result","subtype":"success","is_error":true,"result":"no allowance"}'"#,
            "exit 1",
        ] {
            let (worker, directory) = with_tools(
                "late-fails",
                &format!(
                    r#"tool report '{{"text":"working"}}'; read -r shown; read -r more; result first
echo '{{"type":"user","isReplay":true}}'; echo '{{"type":"assistant","message":{{"content":[]}}}}'
{end}"#
                ),
            );
            let mut user = User(Vec::new(), Vec::new(), vec!["more"]);
            let result = worker.run("it", &Cancel::default(), &mut user).unwrap();
            assert!(
                result.starts_with("first（") && result.contains("没做成"),
                "{result}"
            );
            fs::remove_dir_all(directory).unwrap();
        }
    }

    #[test]
    fn tells_why_it_cannot_go_on() {
        let result =
            json!({"type": "result", "subtype": "success", "is_error": true, "result": "raw"});
        let reason = |messages: &[Value]| {
            let mut watch = Watch::new();
            messages.iter().for_each(|message| watch.see(message));
            watch.result(&result).unwrap_err().to_string()
        };
        let error = |kind: &str| json!({"type": "assistant", "error": kind});
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let limit = |status: &str| {
            let info = json!({"status": status, "resetsAt": now + 2 * 60 * 60 + 90});
            json!({"type": "rate_limit_event", "rate_limit_info": info})
        };
        let used_up = reason(&[limit("rejected"), error("rate_limit")]);
        assert_eq!(used_up, "Claude Code 的额度用完了，大约 2 小时后恢复。");
        assert!(reason(&[limit("allowed"), error("rate_limit")]).contains("太频繁"));
        assert!(reason(&[error("authentication_failed")]).contains("没有登录"));
        let done = |text: &str| {
            let message = json!({"subtype": "success", "is_error": false, "result": text});
            Watch::new().result(&message).map_err(|e| e.to_string())
        };
        assert_eq!(done("删掉了。"), Ok("删掉了。".into()));
        // Somebody else can do it, but not once it has begun.
        let mut watch = Watch::new();
        assert!(watch.result(&result).unwrap_err().is::<NotBegun>());
        watch.steps = 1;
        assert!(!watch.result(&result).unwrap_err().is::<NotBegun>());
        // An error that it got over is not the reason.
        assert_eq!(reason(&[error("rate_limit"), error("")]), "raw");
    }

    #[test]
    fn tells_of_a_long_silence_once_each_time() {
        let mut user = User::default();
        let mut watch = Watch::new();
        watch.last = "ls".into();
        watch.remind(&mut user);
        assert!(user.0.is_empty());
        watch.moved = Instant::now().checked_sub(2 * SILENCE).unwrap();
        watch.remind(&mut user);
        watch.remind(&mut user);
        assert_eq!(user.0, ["ls（已经 6 分钟没有新消息）"]);
        watch.see(&json!({}));
        watch.remind(&mut user);
        assert_eq!(user.0.len(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn the_next_task_uses_the_new_model() {
        // The model is the last argument, if there is one.
        let (worker, directory) = with_tools(
            "model",
            r#"for last; do :; done
            case "$last" in You*) last=usual;; esac
            echo '{"type":"result","subtype":"success","is_error":false,"result":"'"$last"'"}'"#,
        );
        let run = || {
            let mut user = User::default();
            worker.run("a task", &Cancel::default(), &mut user).unwrap()
        };
        assert_eq!(run(), "usual");
        *worker.model.lock().unwrap() = "opus".into();
        assert_eq!(run(), "opus");
        fs::remove_dir_all(directory).unwrap();
    }

    /// Like Claude Code, it ends once there is nothing more to read.
    #[cfg(unix)]
    #[test]
    fn what_it_has_opened_for_the_user_stays_open() {
        let (worker, directory) = with_tools(
            "opened",
            r#"sleep 30 >/dev/null 2>&1 & echo $! >child
echo '{"type":"result","subtype":"success","is_error":false,"result":"open"}'
cat >/dev/null"#,
        );
        let result = worker.run("it", &Cancel::default(), &mut User::default());
        assert_eq!(result.unwrap(), "open");
        let child = directory.join("child");
        // From when the script runs: macOS checks a new program first, which can take seconds.
        let begin = fs::metadata(&child).unwrap().modified().unwrap();
        let time = begin.elapsed().unwrap();
        assert!(time < Duration::from_secs(2), "{time:?}");
        let child = fs::read_to_string(child).unwrap();
        // SAFETY: Signals to the program that this test has started.
        assert_eq!(
            unsafe { libc::kill(child.trim().parse().unwrap(), libc::SIGKILL) },
            0
        );
        fs::remove_dir_all(directory).unwrap();
    }

    /// Something else that it says after its result does not mean that it goes on.
    #[cfg(unix)]
    #[test]
    fn does_not_wait_forever_for_what_was_added() {
        let (worker, directory) = with_tools(
            "idle",
            r#"echo '{"type":"assistant","message":{"content":[{"type":"tool_use","name":"Read","input":{"file_path":"x"}}]}}'
read -r b; echo '{"type":"result","subtype":"success","is_error":false,"result":"first"}'
sleep 0.2; echo '{"type":"rate_limit_event"}'; cat >/dev/null"#,
        );
        let cancel = Cancel::default();
        let token = cancel.clone();
        thread::spawn(move || {
            thread::sleep(2 * GRACE);
            token.cancel();
        });
        let mut user = User(Vec::new(), Vec::new(), vec!["more"]);
        let result = worker.run("it", &cancel, &mut user).unwrap();
        assert!(result.starts_with("first（"), "{result}");
        fs::remove_dir_all(directory).unwrap();
    }

    /// More than fits into the pipe, for a program that does not read it.
    #[cfg(unix)]
    #[test]
    fn a_job_that_does_not_read_its_task_can_be_cancelled() {
        let (worker, directory) = script(
            "deaf",
            r#"read -r hello
echo '{"type":"control_request","request_id":"t","request":{"subtype":"mcp_message","message":{"id":1,"method":"tools/list"}}}'
exec /bin/sleep 2"#,
        );
        let (cancel, begin) = (Cancel::default(), Instant::now());
        let token = cancel.clone();
        thread::spawn(move || {
            thread::sleep(4 * STEP);
            token.cancel();
        });
        let task = "x".repeat(2 << 20);
        let result = worker.run(&task, &cancel, &mut User::default());
        assert!(result.is_err());
        assert!(
            begin.elapsed() < Duration::from_secs(1),
            "{:?}",
            begin.elapsed()
        );
        fs::remove_dir_all(directory).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_cancelled_job_leaves_nothing_running() {
        let (worker, directory) = script("cancel", "sleep 300 & echo $! >child; wait");
        let child = directory.join("child");
        let cancel = Cancel::default();
        let result = thread::scope(|scope| {
            let job = scope.spawn(|| worker.run("it", &cancel, &mut User::default()));
            while fs::read_to_string(&child).unwrap_or_default().is_empty() {
                thread::sleep(STEP);
            }
            cancel.cancel();
            job.join().unwrap()
        });
        assert!(result.is_err());
        let child: i32 = fs::read_to_string(child).unwrap().trim().parse().unwrap();
        // A killed process stays until the system has collected it.
        let gone = (0..40).any(|_| {
            thread::sleep(STEP);
            // SAFETY: Signal 0 only asks whether the process exists.
            unsafe { libc::kill(child, 0) != 0 }
        });
        assert!(gone);
        fs::remove_dir_all(directory).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn cancelled_before_start_does_not_launch_process() {
        let (worker, directory) = script("not-started", "echo started >started");
        let cancel = Cancel::default();
        cancel.cancel();
        let result = worker.run("do something", &cancel, &mut User::default());
        assert!(result.is_err());
        assert!(!directory.join("started").exists());
        fs::remove_dir_all(directory).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn early_error_before_replay_does_not_wait_for_grace() {
        // Outputs an error result before replaying the initial user message, then waits on stdin.
        let (worker, directory) = script(
            "early-err",
            r#"echo '{"type":"result","subtype":"error_during_execution","is_error":true,"result":"not signed in"}'
cat >/dev/null"#,
        );
        let begin = Instant::now();
        let result = worker.run("do something", &Cancel::default(), &mut User::default());
        let elapsed = begin.elapsed();
        fs::remove_dir_all(directory).unwrap();
        assert!(result.is_err());
        assert!(
            elapsed < Duration::from_secs(2),
            "early error before initial replay should not wait 5s GRACE, took {elapsed:?}"
        );
    }

    /// In place of Claude Code with the tools of Mr Six: it looks for the tools, and then gets the task.
    #[cfg(unix)]
    const TOOLS_FIRST: &str = r#"echo "$*" >>calls
result() { echo '{"type":"result","subtype":"success","is_error":false,"result":"'"$1"'","total_cost_usd":9,"model_usage_since_last_result":{"a":{"costUSD":0.2},"b":{"costUSD":0.3}}}'; }
tool() { echo '{"type":"control_request","request_id":"'$1'","request":{"subtype":"mcp_message","message":{"id":1,"method":"tools/call","params":{"name":"'$1'","arguments":'"$2"'}}}}'; }
read -r hello
echo '{"type":"control_request","request_id":"t","request":{"subtype":"mcp_message","message":{"id":1,"method":"tools/list"}}}'
read -r tools; read -r task; echo "$task" >>got
echo '{"type":"system","subtype":"init","permissionMode":"auto","session_id":"s1"}'
echo '{"type":"user","isReplay":true}'
"#;

    #[cfg(unix)]
    fn with_tools(name: &str, text: &str) -> (ClaudeCode, PathBuf) {
        script(name, &format!("{TOOLS_FIRST}{text}"))
    }

    /// Adds something only after the first note.
    #[cfg(unix)]
    struct Slow(User);

    #[cfg(unix)]
    impl Contact for Slow {
        fn progress(&mut self, text: String) {
            self.0.progress(text);
        }
        fn note(&mut self, text: String) {
            self.0.note(text);
        }
        fn added(&mut self) -> Option<String> {
            (!self.0.1.is_empty()).then(|| self.0.added()).flatten()
        }
    }

    /// Each word to the user can make the question be heard again.
    #[cfg(unix)]
    #[test]
    fn nothing_comes_between_a_question_and_its_answer() {
        struct Asked(Vec<String>, Option<Instant>);
        impl Contact for Asked {
            fn progress(&mut self, text: String) {
                self.0.push(text);
            }
            fn note(&mut self, text: String) {
                self.0.push(text);
            }
            fn stands(&mut self, standing: nexus_core::Standing) {
                if standing == nexus_core::Standing::Asking {
                    self.1 = Some(Instant::now());
                }
                self.0.push(format!("{standing:?}"));
            }
            fn added(&mut self) -> Option<String> {
                let late = |since: &mut Instant| since.elapsed() > Duration::from_millis(600);
                self.1.take_if(late).map(|_| "blue".into())
            }
        }
        let (worker, directory) = with_tools(
            "between",
            r#"tool ask_user '{"question":"red or blue?"}'
echo '{"type":"assistant","message":{"content":[{"type":"tool_use","name":"Read","input":{"file_path":"x"}}]}}'
tool report '{"text":"reading"}'
read -r report; read -r answer
tool finish '{"done":true,"say":"It is blue."}'
read -r end; result x"#,
        );
        let mut user = Asked(Vec::new(), None);
        let result = worker.run("paint it", &Cancel::default(), &mut user);
        fs::remove_dir_all(directory).unwrap();
        assert_eq!(result.unwrap(), "It is blue.");
        let begin = ["Working", "red or blue?", "Asking", "Working", "读取文件 x"];
        assert_eq!(user.0[..5], begin);
    }

    /// Adds something half a second after the task began, when the result is there.
    #[cfg(unix)]
    struct AfterFinish<'a>(&'a mut Slow, Option<Instant>);

    #[cfg(unix)]
    impl Contact for AfterFinish<'_> {
        fn progress(&mut self, text: String) {
            self.0.progress(text);
        }
        fn note(&mut self, text: String) {
            self.0.note(text);
        }
        fn added(&mut self) -> Option<String> {
            let begin = *self.1.get_or_insert_with(Instant::now);
            (begin.elapsed() > Duration::from_millis(500)).then(|| self.0.0.added())?
        }
    }

    #[cfg(unix)]
    #[test]
    fn it_can_ask_the_user_and_every_task_is_a_new_conversation() {
        let (worker, directory) = with_tools(
            "tools",
            r#"echo '{"type":"assistant","message":{"content":[{"type":"tool_use","name":"mcp__nexus-worker__ask_user","input":{}}]}}'
tool ask_user '{"question":"red or blue?"}'
echo '{"type":"assistant","message":{"content":[{"type":"tool_use","name":"Read","input":{"file_path":"x"}}]}}'
read -r answer; echo "$answer" >>got
tool finish '{"done":true,"say":"It is blue.","details":"changed x"}'
read -r end; result "not for the user""#,
        );
        for _ in 0..2 {
            let mut user = User(Vec::new(), Vec::new(), vec!["blue"]);
            let result = worker.run("paint it", &Cancel::default(), &mut user);
            assert_eq!(result.unwrap(), "It is blue.");
            assert_eq!(user.0, ["red or blue?", "读取文件 x"]);
            let notes: Vec<_> = user.1.iter().map(String::as_str).collect();
            assert!(
                matches!(notes[..], ["读取文件 x", used, "changed x"] if used.contains("0.50")),
                "{notes:?}"
            );
        }
        let got = fs::read_to_string(directory.join("got")).unwrap();
        assert!(
            got.contains("paint it") && got.contains(r#""text":"blue""#),
            "{got}"
        );
        let calls = fs::read_to_string(directory.join("calls")).unwrap();
        // The instructions have several lines.
        assert_eq!(calls.matches("-p --input-format").count(), 2);
        for own in [
            "--resume",
            "--no-session-persistence",
            "--strict-mcp-config",
            "disableAllHooks",
            "--setting-sources",
        ] {
            assert!(!calls.contains(own), "{own}");
        }
        fs::remove_dir_all(directory).unwrap();
    }

    /// A hook of the user can keep it busy after the result.
    #[cfg(unix)]
    #[test]
    fn the_result_does_not_wait_for_the_end() {
        let (worker, directory) = with_tools(
            "rest",
            r#"tool finish '{"done":true,"say":"ready"}'; read -r end
tool finish '{"done":true,"say":"something else"}'; read -r end
sleep 6.5; tool ask_user '{"question":"who hears this?"}'; read -r answer; echo "$answer" >>got
echo end >>calls; result x"#,
        );
        let begin = Instant::now();
        let mut user = User::default();
        let result = worker.run("one", &Cancel::default(), &mut user);
        assert_eq!(result.unwrap(), "ready");
        assert!(begin.elapsed() < Duration::from_millis(6500) && user.0.is_empty());
        // It goes on until its end, and nobody hears it.
        let calls = || fs::read_to_string(directory.join("calls")).unwrap();
        assert!(!calls().contains("end\n"));
        while !calls().contains("end\n") {
            thread::sleep(STEP);
        }
        let got = fs::read_to_string(directory.join("got")).unwrap();
        assert!(got.contains("The task is over"), "{got}");
        fs::remove_dir_all(directory).unwrap();
    }

    /// What the user adds after the result means that there has to be another one.
    #[cfg(unix)]
    #[test]
    fn it_tells_the_result_of_everything() {
        let (worker, directory) = with_tools(
            "more",
            r#"tool report '{"text":"working"}'; read -r shown
read -r more
tool finish '{"done":true,"say":"first"}'; read -r end; result x
sleep 0.2; echo '{"type":"user","isReplay":true}'; echo '{"type":"assistant","message":{"content":[]}}'
tool finish '{"done":false,"say":"second"}'; read -r end; result x"#,
        );
        let mut user = User(Vec::new(), Vec::new(), vec!["more"]);
        let result = worker.run("it", &Cancel::default(), &mut user);
        assert_eq!(result.unwrap_err().to_string(), "second");
        assert_eq!(user.0, ["working", "first"]);
        fs::remove_dir_all(directory).unwrap();
    }

    /// What it has told is the result, however it ends.
    #[cfg(unix)]
    #[test]
    fn the_result_counts_even_if_it_breaks_down() {
        let (worker, directory) = with_tools(
            "breaks",
            r#"tool finish '{"done":true,"say":"ready","details":"changed x"}'; read -r end; exit 1"#,
        );
        let mut user = User::default();
        let result = worker.run("it", &Cancel::default(), &mut user);
        assert_eq!(result.unwrap(), "ready");
        assert_eq!(user.1, ["changed x"]);
        fs::remove_dir_all(directory).unwrap();
    }

    /// It can end its turn while its subagents still work, and goes on once they are done.
    #[cfg(unix)]
    #[test]
    fn it_can_wait_for_what_it_does_in_the_background() {
        let (worker, directory) = with_tools(
            "background",
            r#"tasks() { echo '{"type":"system","subtype":"background_tasks_changed","tasks":['"$1"']}'; }
tasks '{"task_id":"a"}'; result "I wait for it"
sleep 0.3; tasks ''; echo '{"type":"assistant","message":{"content":[]}}'
tool finish '{"done":true,"say":"all done"}'; read -r end; result x"#,
        );
        let result = worker.run("it", &Cancel::default(), &mut User::default());
        assert_eq!(result.unwrap(), "all done");
        fs::remove_dir_all(directory).unwrap();
    }

    /// A server that it has started in the background never ends.
    #[cfg(unix)]
    #[test]
    fn it_does_not_wait_forever_for_what_it_does_in_the_background() {
        let (worker, directory) = with_tools(
            "endless",
            r#"echo '{"type":"system","subtype":"background_tasks_changed","tasks":[{"task_id":"a"}]}'
result "the server runs"; sleep 1; echo '{"type":"rate_limit_event"}'; read -r end"#,
        );
        let cancel = Cancel::default();
        let late = cancel.clone();
        thread::spawn(move || {
            thread::sleep(Duration::from_secs(10));
            late.cancel();
        });
        let result = worker.run("it", &cancel, &mut User::default()).unwrap();
        assert!(result.starts_with("the server runs（"), "{result}");
        fs::remove_dir_all(directory).unwrap();
    }

    /// Claude Code also lists what only watches something, which may never end.
    #[cfg(unix)]
    #[test]
    fn it_does_not_wait_for_what_is_no_work() {
        let (worker, directory) = with_tools(
            "ambient",
            r#"echo '{"type":"system","subtype":"background_tasks_changed","tasks":[{"task_id":"a","ambient":true}]}'
result "all done"; read -r end"#,
        );
        let cancel = Cancel::default();
        let late = cancel.clone();
        thread::spawn(move || {
            thread::sleep(Duration::from_secs(5));
            late.cancel();
        });
        let result = worker.run("it", &cancel, &mut User::default());
        assert_eq!(result.unwrap(), "all done");
        fs::remove_dir_all(directory).unwrap();
    }
}
