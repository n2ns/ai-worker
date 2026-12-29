//! The hooks of the user: commands that run at certain moments of a task of the worker within Mr Six, in
//! the format of Claude Code. Other programs can follow and steer the task with them, without Mr Six
//! knowing any of these programs.

use crate::shell::{self, End};
use fancy_regex::Regex;
use nexus_core::Cancel;
use serde_json::{Value, json};
use std::{
    path::{Path, PathBuf},
    process::Command,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
        mpsc::{Receiver, Sender, channel},
    },
    thread,
    time::Duration,
};

/// How long a hook may take that does not say it itself, as in Claude Code.
const USUAL: Duration = Duration::from_secs(600);
/// The same for one that hears what the user says.
const PROMPT: Duration = Duration::from_secs(30);
/// The program may be about to end.
const GOODBYE: Duration = Duration::from_secs(3);
/// The most characters that the model gets from one hook.
const LONGEST: usize = 10_000;
/// The exit code with which a hook objects, or wakes a task that waits.
const OBJECTS: i32 = 2;

#[derive(Clone)]
struct Hook {
    event: String,
    /// For which tools, or for which kinds of the event. None for all.
    only: Option<Only>,
    command: String,
    limit: Option<Duration>,
    /// Nobody waits for it.
    aside: bool,
    /// The same, but it can wake the task.
    wakes: bool,
}

/// The two kinds of a matcher in Claude Code.
#[derive(Clone)]
enum Only {
    Names(Vec<String>),
    /// It can match anywhere in the name.
    Pattern(Regex),
}

impl Only {
    /// None fits everything.
    fn new(text: &str) -> Result<Option<Self>, String> {
        let plain = |c: char| c.is_ascii_alphanumeric() || "_- ,|".contains(c);
        Ok(match text {
            "" | "*" => None,
            text if text.chars().all(plain) => {
                let names = text.split(['|', ',']).map(|name| name.trim().to_owned());
                Some(Self::Names(names.collect()))
            }
            text => Some(Self::Pattern(
                Regex::new(text).map_err(|_| "a matcher is no pattern")?,
            )),
        })
    }

    /// Hooks for commands name the tool of Claude Code, which on Windows has another name here.
    fn fits(&self, kind: &str) -> bool {
        self.is(kind) || kind == "PowerShell" && self.is("Bash")
    }

    fn is(&self, kind: &str) -> bool {
        match self {
            Self::Names(names) => names.iter().any(|name| name == kind),
            // One that is too hard to decide could be there to object.
            Self::Pattern(pattern) => pattern.is_match(kind).unwrap_or(true),
        }
    }
}

/// What the hooks of one event want.
#[derive(Debug, Default, PartialEq)]
pub struct Outcome {
    /// For the model to know.
    pub context: Vec<String>,
    /// Why this must not happen, or why the task must go on.
    pub objection: Option<String>,
    /// Why the whole task has to end.
    pub end: Option<String>,
    /// The arguments that the tool gets instead.
    pub arguments: Option<Value>,
}

/// One task, as the hooks and the servers with tools know it.
pub struct Session {
    pub id: String,
    folder: PathBuf,
    hooks: Vec<Hook>,
    /// Ends those that could still wake the task when it is over.
    over: Cancel,
    /// Ends those that wait since the last answer of the model.
    waits: Mutex<Cancel>,
    waiting: Arc<AtomicUsize>,
    wake: Sender<String>,
    woken: Mutex<Receiver<String>>,
}

impl Session {
    /// Read the hooks from this file, which need not be there. They run in the folder.
    pub fn new(place: Option<(&Path, &Path)>) -> Self {
        let hooks = place.map_or_else(Vec::new, |(file, _)| {
            read(file).unwrap_or_else(|problem| {
                log::warn!("the hooks cannot be used: {problem}");
                Vec::new()
            })
        });
        let (wake, woken) = channel();
        Self {
            id: uuid::Uuid::new_v4().to_string(),
            folder: place.map_or_else(PathBuf::new, |(_, folder)| folder.into()),
            hooks,
            over: Cancel::default(),
            waits: Mutex::default(),
            waiting: Arc::default(),
            wake,
            woken: Mutex::new(woken),
        }
    }

    /// Whether a hook can wake the task after an answer of the model.
    pub fn can_wait(&self) -> bool {
        self.hooks
            .iter()
            .any(|hook| hook.event == "Stop" && hook.wakes)
    }

    /// Whether something still runs that can wake the task.
    pub fn waits(&self) -> bool {
        self.waiting.load(Ordering::Acquire) > 0
    }

    /// What a hook has woken the task with.
    pub fn woken(&self) -> Option<String> {
        self.woken.lock().unwrap().try_recv().ok()
    }

    /// The task begins, or goes on `again` after a restart.
    pub fn start(&self, again: bool, cancel: &Cancel) -> Outcome {
        let source = if again { "resume" } else { "startup" };
        self.tell("SessionStart", source, json!({"source": source}), cancel)
    }

    pub fn prompt(&self, text: &str, cancel: &Cancel) -> Outcome {
        self.tell("UserPromptSubmit", "", json!({"prompt": text}), cancel)
    }

    pub fn before(&self, id: &str, tool: &str, arguments: &Value, cancel: &Cancel) -> Outcome {
        let tool = name(tool);
        let input = json!({"tool_name": tool, "tool_input": arguments, "tool_use_id": id});
        self.tell("PreToolUse", &tool, input, cancel)
    }

    pub fn after(
        &self,
        id: &str,
        tool: &str,
        arguments: &Value,
        result: Result<&str, &str>,
        cancel: &Cancel,
    ) -> Outcome {
        let tool = name(tool);
        let mut input = json!({"tool_name": tool, "tool_input": arguments, "tool_use_id": id});
        let event = match result {
            Ok(text) => {
                input["tool_response"] = text.into();
                "PostToolUse"
            }
            Err(text) => {
                input["error"] = text.into();
                "PostToolUseFailure"
            }
        };
        self.tell(event, &tool, input, cancel)
    }

    /// The model has given an answer. Unless the task `waits` now, those that could wake it do not begin.
    pub fn stop(&self, again: bool, answer: &str, waits: bool, cancel: &Cancel) -> Outcome {
        self.rest();
        let input = json!({"stop_hook_active": again, "last_assistant_message": answer});
        if !waits {
            return self.run("Stop", "", input, cancel, false);
        }
        self.tell("Stop", "", input, cancel)
    }

    /// End those that wait since the last answer.
    pub fn rest(&self) {
        std::mem::take(&mut *self.waits.lock().unwrap()).cancel();
    }

    /// The task is over.
    pub fn end(&self) {
        self.rest();
        self.over.cancel();
        // The task may be cancelled, but the hooks still hear of its end.
        let never = Cancel::default();
        self.run(
            "SessionEnd",
            "other",
            json!({"reason": "other"}),
            &never,
            false,
        );
    }

    fn tell(&self, event: &str, kind: &str, input: Value, cancel: &Cancel) -> Outcome {
        self.run(event, kind, input, cancel, true)
    }

    fn run(
        &self,
        event: &str,
        kind: &str,
        mut input: Value,
        cancel: &Cancel,
        waking: bool,
    ) -> Outcome {
        let fits = |hook: &&Hook| {
            hook.event == event
                && (waking || !hook.wakes)
                && hook.only.as_ref().is_none_or(|only| only.fits(kind))
        };
        let hooks: Vec<_> = self.hooks.iter().filter(fits).collect();
        if hooks.is_empty() {
            return Outcome::default();
        }
        input["session_id"] = self.id.as_str().into();
        input["hook_event_name"] = event.into();
        input["cwd"] = self.folder.to_string_lossy().into();
        let input = input.to_string();
        if let Err(error) = std::fs::create_dir_all(&self.folder) {
            log::warn!("there is no folder for the hooks: {error}");
        }
        let mut all = Outcome::default();
        thread::scope(|scope| {
            let mut answers = Vec::new();
            for hook in hooks {
                if hook.aside || hook.wakes {
                    self.run_aside(hook, &input);
                    continue;
                }
                let input = &input;
                answers.push(scope.spawn(move || {
                    let usual = if event == "UserPromptSubmit" {
                        PROMPT
                    } else {
                        USUAL
                    };
                    let mut limit = hook.limit.unwrap_or(usual);
                    if event == "SessionEnd" {
                        limit = limit.min(GOODBYE);
                    }
                    let stop = || cancel.cancelled();
                    run(hook, &self.folder, input, limit, &stop)
                }));
            }
            for answer in answers {
                match answer.join() {
                    Ok(Ok(answer)) => all.take(event, answer),
                    Ok(Err(problem)) => log::warn!("a hook of {event} {problem}"),
                    Err(_) => log::error!("a hook of {event} crashed"),
                }
            }
        });
        all
    }

    /// Run one that nobody waits for.
    fn run_aside(&self, hook: &Hook, input: &str) {
        let (hook, input, folder) = (hook.clone(), input.to_owned(), self.folder.clone());
        let over = self.over.clone();
        // Another answer of the model starts those of the last one again.
        let waits = (hook.event == "Stop").then(|| self.waits.lock().unwrap().clone());
        let (wake, waiting) = (self.wake.clone(), self.waiting.clone());
        if hook.wakes {
            waiting.fetch_add(1, Ordering::AcqRel);
        }
        thread::spawn(move || {
            // One that cannot wake the task may still finish what it does after the end.
            let stop = || {
                hook.wakes && (over.cancelled() || waits.as_ref().is_some_and(Cancel::cancelled))
            };
            let answer = run(&hook, &folder, &input, hook.limit.unwrap_or(USUAL), &stop);
            match answer {
                Ok(answer) if hook.wakes && answer.code == OBJECTS && !over.cancelled() => {
                    // Also if nobody waits any more: it may have taken a message that comes only once.
                    let text = [answer.errors, answer.output];
                    let text = text.into_iter().find(|text| !text.trim().is_empty());
                    let _ = wake.send(shorten(&text.unwrap_or_default()));
                }
                Ok(_) => {}
                Err(problem) if !stop() => log::warn!("a hook of {} {problem}", hook.event),
                Err(_) => {}
            }
            // Only now, so that nobody sees that it has ended before what it says is there.
            if hook.wakes {
                waiting.fetch_sub(1, Ordering::AcqRel);
            }
        });
    }
}

impl Outcome {
    fn take(&mut self, event: &str, answer: Answer) {
        let text = |value: &Value| {
            let text = value.as_str().unwrap_or_default().trim();
            (!text.is_empty()).then(|| shorten(text))
        };
        let none = || "a hook objects".to_owned();
        if answer.code == OBJECTS {
            let why = text(&answer.errors.as_str().into()).unwrap_or_else(none);
            self.objection.get_or_insert(why);
            return;
        }
        if answer.code != 0 {
            // What it has written can hold anything.
            log::warn!("a hook of {event} failed with the code {}", answer.code);
            return;
        }
        let output = serde_json::from_str::<Value>(&answer.output);
        let Some(output) = output.ok().filter(Value::is_object) else {
            if matches!(event, "SessionStart" | "UserPromptSubmit") {
                self.context.extend(text(&answer.output.into()));
            }
            return;
        };
        if output["continue"] == false {
            let why = text(&output["stopReason"]).unwrap_or_else(none);
            self.end.get_or_insert(why);
        }
        if output["decision"] == "block" {
            let why = text(&output["reason"]).unwrap_or_else(none);
            self.objection.get_or_insert(why);
        }
        let more = &output["hookSpecificOutput"];
        self.context.extend(text(&more["additionalContext"]));
        // Nobody is there who could be asked.
        if matches!(more["permissionDecision"].as_str(), Some("deny" | "ask")) {
            let why = text(&more["permissionDecisionReason"]).unwrap_or_else(none);
            self.objection.get_or_insert(why);
        }
        if more["updatedInput"].is_object() {
            self.arguments = Some(more["updatedInput"].clone());
        }
    }
}

/// The tools of a server are called this in the hooks of Claude Code.
pub fn name(tool: &str) -> String {
    if tool.contains("__") {
        format!("mcp__{tool}")
    } else {
        tool.into()
    }
}

fn read(file: &Path) -> Result<Vec<Hook>, String> {
    let text = match std::fs::read_to_string(file) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        text => text.map_err(|error| error.to_string())?,
    };
    // The reason can quote the file, which can hold keys.
    let all: Value = serde_json::from_str(text.trim_start_matches('\u{feff}'))
        .map_err(|error| format!("no JSON in line {}", error.line()))?;
    let Some(events) = all["hooks"].as_object() else {
        return Err("there is no object “hooks”".into());
    };
    let mut hooks = Vec::new();
    for (event, groups) in events {
        for group in groups.as_array().into_iter().flatten() {
            let matcher = match event.as_str() {
                // Claude Code ignores it for these.
                "Stop" | "UserPromptSubmit" => "",
                _ => group["matcher"].as_str().unwrap_or_default(),
            };
            let only = Only::new(matcher).unwrap_or_else(|problem| {
                // It could be there to object, so it is better asked too often than never.
                log::warn!("{problem}, so its hooks of {event} run every time");
                None
            });
            for hook in group["hooks"].as_array().into_iter().flatten() {
                let command = hook["command"].as_str().unwrap_or_default().trim();
                if hook["type"] != "command" || command.is_empty() {
                    log::warn!("a hook of {event} is left out, because it is no command");
                    continue;
                }
                hooks.push(Hook {
                    event: event.clone(),
                    only: only.clone(),
                    command: command.into(),
                    limit: hook["timeout"]
                        .as_f64()
                        .and_then(|seconds| Duration::try_from_secs_f64(seconds).ok()),
                    aside: hook["async"] == true,
                    wakes: hook["asyncRewake"] == true,
                });
            }
        }
    }
    Ok(hooks)
}

struct Answer {
    code: i32,
    output: String,
    errors: String,
}

/// Run a hook to its end. An error says what went wrong, without what the hook has written.
fn run(
    hook: &Hook,
    folder: &Path,
    input: &str,
    limit: Duration,
    stop: &dyn Fn() -> bool,
) -> Result<Answer, String> {
    let mut command = command(&hook.command);
    command.current_dir(folder);
    let answer = shell::run(&mut command, input.to_owned(), limit, stop)?;
    match answer.end {
        End::Code(code) => Ok(Answer {
            code,
            output: answer.output.beginning(),
            errors: answer.errors.beginning(),
        }),
        End::Stopped => Err("is stopped".into()),
        End::TooLong => Err(format!("does not end within {} s", limit.as_secs())),
    }
}

#[cfg(unix)]
fn command(text: &str) -> Command {
    let mut command = Command::new("sh");
    command.args(["-c", text]);
    command
}

#[cfg(windows)]
fn command(text: &str) -> Command {
    use std::os::windows::process::CommandExt;
    let mut command = Command::new("cmd");
    // It takes away only the outer quotes then, and leaves those of the paths.
    command.raw_arg(format!("/D /S /C \"{text}\""));
    command
}

fn shorten(text: &str) -> String {
    text.trim().chars().take(LONGEST).collect()
}

#[cfg(all(test, unix))]
pub(crate) mod tests {
    use super::*;
    use crate::shell::LOOK;
    use std::time::Instant;

    /// A file with hooks in a folder of its own, which goes with it.
    pub(crate) struct Folder(PathBuf);
    impl Folder {
        pub(crate) fn new(name: &str, hooks: Value) -> Self {
            let name = format!("nexus-hooks-{name}-{}", std::process::id());
            let folder = std::env::temp_dir().join(name);
            std::fs::create_dir_all(&folder).unwrap();
            let text = json!({"hooks": hooks}).to_string();
            std::fs::write(folder.join("hooks.json"), text).unwrap();
            Self(folder)
        }
        pub(crate) fn file(&self) -> PathBuf {
            self.0.join("hooks.json")
        }
        pub(crate) fn place(&self) -> Option<(PathBuf, PathBuf)> {
            Some((self.file(), self.0.clone()))
        }
        pub(crate) fn read(&self, name: &str) -> String {
            std::fs::read_to_string(self.0.join(name)).unwrap_or_default()
        }
    }
    impl Drop for Folder {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    pub(crate) fn hook(command: &str) -> Value {
        json!([{"hooks": [{"type": "command", "command": command}]}])
    }

    #[test]
    fn a_guard_for_commands_also_sees_those_of_windows() {
        for matcher in ["Bash", "Edit|Bash", "^Bash$"] {
            let only = Only::new(matcher).unwrap().unwrap();
            assert!(only.fits("PowerShell") && only.fits("Bash"), "{matcher}");
            assert!(!only.fits("Read"));
        }
        let only = Only::new("PowerShell").unwrap().unwrap();
        assert!(only.fits("PowerShell") && !only.fits("Bash"));
    }

    #[test]
    fn a_hook_gets_the_event_and_says_what_it_wants() {
        let deny = r#"echo '{"hookSpecificOutput":{"permissionDecision":"deny","permissionDecisionReason":"not this"}}'"#;
        let mut before = hook(deny);
        before[0]["matcher"] = "mcp__mail__.*".into();
        let folder = Folder::new(
            "says",
            json!({
                "SessionStart": hook("cat > start; echo hello"),
                "UserPromptSubmit": hook("echo no >&2; exit 2"),
                "PreToolUse": before,
                "PostToolUse": hook(r#"echo '{"decision":"block","reason":"look again","hookSpecificOutput":{"additionalContext":"more"}}'"#),
                "Stop": hook(r#"echo '{"continue":false,"stopReason":"enough"}'"#),
                "SessionEnd": hook("exit 1"),
            }),
        );
        let session = Session::new(Some((&folder.file(), &folder.0)));
        let cancel = Cancel::default();
        assert_eq!(session.start(false, &cancel).context, ["hello"]);
        let seen: Value = serde_json::from_str(&folder.read("start")).unwrap();
        assert_eq!(seen["session_id"], *session.id);
        assert_eq!(seen["hook_event_name"], "SessionStart");
        assert_eq!(seen["source"], "startup");
        let objection = |outcome: Outcome| outcome.objection.unwrap_or_default();
        assert_eq!(objection(session.prompt("task", &cancel)), "no");
        let before = |tool| session.before("1", tool, &json!({}), &cancel);
        assert_eq!(objection(before("mail__send")), "not this");
        assert_eq!(before("read_skill"), Outcome::default());
        let after = session.after("1", "a", &json!({}), Ok("text"), &cancel);
        assert_eq!(after.context, ["more"]);
        assert_eq!(objection(after), "look again");
        let stop = session.stop(false, "done", false, &cancel);
        assert_eq!(stop.end.as_deref(), Some("enough"));
        session.end();
    }

    #[test]
    fn a_matcher_is_a_list_of_names_or_a_pattern() {
        for (matcher, fits) in [
            ("mcp__mail__send, mcp__mail__read", true),
            ("read_skill|mcp__mail__send", true),
            ("mcp__mail", false),
            ("^mcp__mail", true),
            ("mail.*", true),
            ("^(?!mcp__safe).*", true),
            ("^(?!mcp__mail).*", false),
        ] {
            let only = Only::new(matcher).unwrap().unwrap();
            assert_eq!(only.fits("mcp__mail__send"), fits, "{matcher}");
        }
        let mut broken = hook("echo no >&2; exit 2");
        broken[0]["matcher"] = "(".into();
        let mut any = hook("echo no >&2; exit 2");
        any[0]["matcher"] = "Bash".into();
        let folder = Folder::new(
            "matcher",
            json!({"PreToolUse": broken, "Stop": any, "UserPromptSubmit": any}),
        );
        let session = Session::new(Some((&folder.file(), &folder.0)));
        let cancel = Cancel::default();
        for outcome in [
            session.before("1", "a", &json!({}), &cancel),
            session.prompt("", &cancel),
            session.stop(false, "", false, &cancel),
        ] {
            assert_eq!(outcome.objection.as_deref(), Some("no"));
        }
    }

    #[test]
    fn one_that_nobody_waits_for_finishes_after_the_end() {
        let mut stop = hook("sleep 0.3; touch stopped");
        stop[0]["hooks"][0]["async"] = true.into();
        let mut end = hook("sleep 0.3; touch ended");
        end[0]["hooks"][0]["async"] = true.into();
        let folder = Folder::new("aside", json!({"Stop": stop, "SessionEnd": end}));
        let session = Session::new(Some((&folder.file(), &folder.0)));
        session.stop(false, "", false, &Cancel::default());
        session.end();
        let begin = Instant::now();
        while !(folder.0.join("stopped").exists() && folder.0.join("ended").exists()) {
            assert!(begin.elapsed() < Duration::from_secs(5));
            thread::sleep(LOOK);
        }
    }

    #[test]
    fn what_a_hook_has_heard_reaches_the_task_even_if_it_waits_no_more() {
        // What it leaves running holds its output open, so it takes a moment until its words are read.
        let mut stop = hook("echo hello >&2; sleep 1 & touch heard; exit 2");
        stop[0]["hooks"][0]["asyncRewake"] = true.into();
        let folder = Folder::new("heard", json!({"Stop": stop}));
        let session = Session::new(Some((&folder.file(), &folder.0)));
        session.stop(false, "", true, &Cancel::default());
        while !folder.0.join("heard").exists() {
            thread::sleep(LOOK);
        }
        thread::sleep(Duration::from_millis(150));
        session.rest();
        while session.waits() {
            thread::sleep(LOOK);
        }
        assert_eq!(session.woken().as_deref(), Some("hello"));
    }

    #[test]
    fn a_hook_that_writes_without_end_or_does_not_want_to_end_does_no_harm() {
        let mut much = hook("yes");
        much[0]["hooks"][0]["timeout"] = 0.3.into();
        let folder = Folder::new(
            "much",
            json!({
                "SessionStart": much,
                "UserPromptSubmit": hook("head -c 3000000 /dev/zero | tr '\\0' a"),
                "SessionEnd": hook("trap '' TERM; while :; do sleep 0.1; done"),
            }),
        );
        let session = Session::new(Some((&folder.file(), &folder.0)));
        let cancel = Cancel::default();
        assert_eq!(session.start(false, &cancel), Outcome::default());
        assert_eq!(session.prompt("", &cancel).context[0].len(), LONGEST);
        let begin = Instant::now();
        session.end();
        assert!(begin.elapsed() < GOODBYE + Duration::from_secs(2));
    }

    #[test]
    fn a_hook_that_takes_too_long_or_a_cancelled_task_is_not_waited_for() {
        let mut slow = hook("sleep 20");
        slow[0]["hooks"][0]["timeout"] = 0.1.into();
        let folder = Folder::new(
            "slow",
            json!({"Stop": slow, "SessionStart": hook("sleep 20")}),
        );
        let session = Session::new(Some((&folder.file(), &folder.0)));
        let begin = Instant::now();
        let cancel = Cancel::default();
        assert_eq!(session.stop(false, "", false, &cancel), Outcome::default());
        cancel.cancel();
        assert_eq!(session.start(false, &cancel), Outcome::default());
        assert!(begin.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn a_broken_file_or_none_means_no_hooks() {
        let folder = Folder::new("broken", json!({}));
        std::fs::write(folder.file(), "{").unwrap();
        assert!(read(&folder.file()).is_err());
        assert!(
            Session::new(Some((&folder.file(), &folder.0)))
                .hooks
                .is_empty()
        );
        assert!(read(&folder.0.join("none.json")).unwrap().is_empty());
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    /// Such as those that npm packages write: two quoted paths, and words after them.
    #[test]
    fn a_command_with_quoted_paths_gets_the_event_and_is_heard() {
        let folder = std::env::temp_dir().join(format!("nexus hooks {}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        let script = folder.join("a hook.cmd");
        std::fs::write(
            &script,
            "@findstr session_id >seen\r\n@echo %1 1>&2\r\n@exit /b 2\r\n",
        )
        .unwrap();
        let system = std::env::var("ComSpec").unwrap();
        let command = format!("\"{system}\" /d /c call \"{}\" hook", script.display());
        let hooks = json!({"hooks": {"UserPromptSubmit": [{"hooks": [{"type": "command", "command": command}]}]}});
        let file = folder.join("hooks.json");
        std::fs::write(&file, hooks.to_string()).unwrap();
        let session = Session::new(Some((&file, &folder)));
        let outcome = session.prompt("你好", &Cancel::default());
        let seen = std::fs::read_to_string(folder.join("seen")).unwrap_or_default();
        let _ = std::fs::remove_dir_all(&folder);
        assert_eq!(outcome.objection.as_deref(), Some("hook"));
        assert!(seen.contains("你好") && seen.contains(&session.id));
    }
}
