//! Takes the tasks assigned to this session, one after the other, and reports their results.
//!
//! The queue is the Host's: what to do next is always read from there, so nothing has to be remembered here
//! about tasks that wait, were cancelled or were interrupted. Only a finished result that the Host does not
//! have yet, and messages for the tasks, are kept in files.

use crate::{
    Happened,
    contact::Line,
    file,
    letters::{Added, Letters},
    services::{FromHost, told},
    work::Work,
};
use nexus_core::Cancel;
use nexus_language::tr;
use nexus_link::{LinkError, Session, Wake};
use nexus_module::{Event, Modules};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::HashSet,
    fs,
    panic::{AssertUnwindSafe, catch_unwind},
    path::{Path, PathBuf},
    sync::{Arc, mpsc::Sender},
    thread,
};

/// The most characters that the Host takes in a report.
const REPORT: usize = 2400;
/// Of the waiting tasks in one answer, whose briefs together have to fit into a frame.
const LISTED: usize = 100;

pub struct Tasks {
    session: Arc<Session>,
    services: Arc<FromHost>,
    pub modules: Modules,
    work: Arc<dyn Work>,
    root: PathBuf,
    happened: Sender<Happened>,
    /// The Host knows the session on the present connection.
    pub registered: bool,
    /// The Host takes the session for working, until `Stop`.
    turn: bool,
    /// There may be something new at the Host.
    look: bool,
    current: Option<Current>,
    unsent: Option<Outcome>,
    letters: Letters,
    /// Dispatches whose report the Host does not take. They are not begun again.
    refused: HashSet<String>,
}

struct Current {
    /// As the Host has told it.
    task: Value,
    revision: u64,
    cancel: Cancel,
    /// What the work gets from other sessions, and the IDs of all that it has got.
    added: Added,
    given: Vec<String>,
    /// Keep only the latest state across a disconnect. A question supersedes progress.
    pending: Option<(&'static str, String)>,
}

/// A finished task.
#[derive(Serialize, Deserialize)]
struct Outcome {
    task: String,
    title: String,
    dispatch: String,
    revision: u64,
    status: String,
    report: String,
    /// The file with the whole result if the report is too short for it.
    file: Option<PathBuf>,
}

fn text(value: &Value) -> &str {
    value.as_str().unwrap_or_default()
}

/// The Host will answer the same if it is asked again.
fn refusal(error: &LinkError) -> bool {
    matches!(error, LinkError::Refused { status: 400, .. })
}

impl Tasks {
    pub fn new(
        session: Arc<Session>,
        services: Arc<FromHost>,
        modules: Modules,
        work: Arc<dyn Work>,
        root: PathBuf,
        happened: Sender<Happened>,
    ) -> Result<Self, String> {
        let unsent = file::load(&unsent(&root))?;
        let letters = Letters::load(&root)?;
        Ok(Self {
            session,
            services,
            modules,
            work,
            root,
            happened,
            registered: false,
            turn: false,
            look: false,
            current: None,
            unsent,
            letters,
            refused: HashSet::new(),
        })
    }

    pub fn registered(&mut self) {
        self.registered = true;
        self.look = true;
    }

    pub fn woken(&mut self, wake: &Wake) {
        // The assignments in it are in the list of the Host as well, so a crash loses none.
        self.letters.told(&wake.text);
        if let Err(error) = self.session.handled(wake) {
            log::error!("cannot remember that messages were handled: {error}");
        }
        self.turn = true;
        self.look = true;
    }

    /// Do what can be done now. What the Host has not answered is tried again with the next call.
    pub fn go(&mut self, updating: bool) -> Result<bool, LinkError> {
        if self.registered {
            self.deliver()?;
        }
        // Stop before the next assignment, even with a queue. Keep serving asks and
        // cancellations until the work ends, and keep any unreported result alive.
        if updating && self.current.is_none() && self.unsent.is_none() {
            return Ok(true);
        }
        if !self.registered {
            return Ok(false);
        }
        if self.look {
            for task in self.services.changed()? {
                self.modules.tell(Event::Task(task));
            }
        }
        self.check()?;
        self.tell()?;
        self.hear()?;
        while self.look && self.current.is_none() {
            match self.next()? {
                Some(task) => self.begin(task)?,
                None => self.look = false,
            }
        }
        if self.current.is_none() {
            self.letters.refuse(&self.session)?;
        }
        if self.turn && self.current.is_none() {
            // What has arrived meanwhile comes as the next wake.
            self.turn = false;
            self.session.event("Stop", Value::Null)?;
        }
        Ok(false)
    }

    /// Report a question, a resume or real progress on the current dispatch.
    fn tell(&mut self) -> Result<(), LinkError> {
        if let Some(current) = &mut self.current
            && !current.cancel.cancelled()
            && let Some((status, said)) = &current.pending
        {
            let id = text(&current.task["id"]);
            let dispatch = text(&current.task["dispatch"]["id"]);
            let (report, file) = fit(&self.root, dispatch, said.clone());
            let mut args = json!({
                "taskId": id,
                "dispatchId": dispatch,
                "status": status,
                "report": report,
                "expectedRevision": current.revision,
            });
            if let Some(file) = file {
                args["result_uri"] = file.to_string_lossy().into();
            }
            match self.session.call("report_task", args) {
                Ok(receipt) => {
                    log::info!("task {id} is reported as {status}");
                    let next = current.revision + 1;
                    current.revision = receipt["revision"].as_u64().unwrap_or(next);
                }
                // The next look tells whether the task is still wanted.
                Err(error) if refusal(&error) => {
                    log::warn!("task {id} cannot be reported as {status}: {error}");
                }
                Err(error) => return Err(error),
            }
            current.pending = None;
        }
        Ok(())
    }

    /// Hand to the present task what other sessions have written to it. During a turn, the Host tells
    /// nothing by itself.
    fn hear(&mut self) -> Result<(), LinkError> {
        if self.turn {
            self.letters.fetch(&self.session)?;
        }
        self.give();
        Ok(())
    }

    fn give(&mut self) {
        if let Some(current) = &mut self.current {
            let owner = text(&current.task["dispatch"]["ownerId"]);
            let id = text(&current.task["id"]);
            let (given, added) = (&mut current.given, &current.added);
            self.letters.give(id, owner, given, added);
        }
    }

    /// The task has taken what was written to it.
    pub fn heard(&mut self) {
        if let Some(current) = &self.current {
            self.letters.taken(&current.given, &current.added);
        }
    }

    pub fn progress(&mut self, text: String) {
        if let Some(current) = &mut self.current {
            current.pending = Some(("accepted", text));
        }
    }

    /// The present task has a question, or goes on.
    pub fn asks(&mut self, question: Option<String>) {
        let Some(current) = &mut self.current else {
            return;
        };
        current.pending = Some(match question {
            Some(question) => {
                let how = tr!(
                    "（任务停在这里等回答。用 reply 或 send 把回答发给我，就接着做。）",
                    "(The task waits for the answer. Send it to me with reply or send, and the task goes on.)"
                );
                ("blocked", format!("{question}\n\n{how}"))
            }
            None => ("accepted", tr!("接着做。", "Goes on.")),
        });
    }

    /// The program ends: stop the present work, which goes on after the next start. Returns whether there
    /// is any.
    pub fn stop(&self) -> bool {
        if let Some(current) = &self.current {
            current.cancel.cancel();
        }
        self.current.is_some()
    }

    /// The task to do now: the one that was interrupted, or else the oldest.
    fn next(&self) -> Result<Option<Value>, LinkError> {
        for status in ["running", "pending"] {
            let args =
                json!({"assigneeId": self.session.address(), "status": status, "limit": LISTED});
            let mut listed = self.session.call("list_tasks", args)?;
            let Value::Array(tasks) = listed["tasks"].take() else {
                continue;
            };
            // The Host lists the newest first.
            let mut tasks = tasks.into_iter().rev();
            let open = |task: &Value| !self.refused.contains(text(&task["dispatch"]["id"]));
            if let Some(task) = tasks.find(open) {
                return Ok(Some(task));
            }
        }
        Ok(None)
    }

    fn begin(&mut self, mut task: Value) -> Result<(), LinkError> {
        let id = text(&task["id"]).to_owned();
        let dispatch = text(&task["dispatch"]["id"]).to_owned();
        let mut revision = task["dispatch"]["revision"].as_u64().unwrap_or_default();
        // One that was asking something has to be told as well that it goes on.
        let again = task["dispatch"]["status"] != "assigned";
        if task["dispatch"]["status"] == "accepted" {
            log::info!("task {id} was interrupted and begins again");
        } else {
            let args = json!({
                "taskId": id,
                "dispatchId": dispatch,
                "status": "accepted",
                "report": tr!("开始做了。", "Started."),
                "expectedRevision": revision,
            });
            match self.session.call("report_task", args) {
                Ok(receipt) => revision = receipt["revision"].as_u64().unwrap_or(revision + 1),
                Err(error) if refusal(&error) => {
                    log::warn!("task {id} cannot begin: {error}");
                    self.refused.insert(dispatch);
                    return Ok(());
                }
                Err(error) => return Err(error),
            }
            log::info!("task {id} begins");
        }
        task["status"] = "running".into();
        self.modules.tell(Event::Task(told(&task)));

        let (cancel, added) = (Cancel::default(), Added::default());
        let mut line = Line {
            number: number(&dispatch),
            added: added.clone(),
            happened: self.happened.clone(),
            last: String::new(),
            asks: false,
            steps: 0,
            details: String::new(),
        };
        let (work, stop) = (self.work.clone(), cancel.clone());
        let brief = text(&task["dispatch"]["brief"]).to_owned();
        let run = move || {
            let run = || work.run(&brief, again, &stop, &mut line);
            let result = catch_unwind(AssertUnwindSafe(run));
            let result = result.unwrap_or_else(|_| Err("The worker has crashed on this.".into()));
            let details = std::mem::take(&mut line.details);
            let whole = |text: String| match &*details {
                "" => text,
                details => format!("{text}\n\n{details}"),
            };
            let result = result.map(whole).map_err(whole);
            let _ = line.happened.send(Happened::Done(result));
        };
        self.current = Some(Current {
            task,
            revision,
            cancel,
            added,
            given: Vec::new(),
            pending: None,
        });
        self.give();
        if let Err(error) = thread::Builder::new().name("work".into()).spawn(run) {
            self.done(Err(format!("The worker cannot begin: {error}")));
        }
        if !self.turn {
            self.turn = true;
            // The answer has the messages that wait: the tasks among them are in the list.
            let answer = self.session.event("UserPromptSubmit", Value::Null)?;
            let context = &answer["hookSpecificOutput"]["additionalContext"];
            self.letters.told(text(context));
            self.hear()?;
        }
        Ok(())
    }

    /// Stop the present work if the task was cancelled, has expired or went to somebody else.
    fn check(&mut self) -> Result<(), LinkError> {
        let Some(current) = &mut self.current else {
            return Ok(());
        };
        if current.cancel.cancelled() {
            return Ok(());
        }
        let id = text(&current.task["id"]);
        let task = self.session.call("get_task", json!({"taskId": id}))?;
        let open = matches!(text(&task["status"]), "pending" | "running");
        if !open || task["dispatch"]["id"] != current.task["dispatch"]["id"] {
            log::info!("task {id} is not wanted any more: {}", task["status"]);
            current.cancel.cancel();
            self.modules.tell(Event::Task(told(&task)));
        } else if let Some(revision) = task["dispatch"]["revision"].as_u64() {
            // A prior report may have reached the Host just before the connection broke.
            current.revision = revision;
        }
        Ok(())
    }

    /// The work has ended.
    pub fn done(&mut self, result: Result<String, String>) {
        let Some(current) = self.current.take() else {
            return;
        };
        self.look = true;
        self.letters.taken(&current.given, &current.added);
        if current.cancel.cancelled() {
            return;
        }
        let (status, result) = match result {
            Ok(result) => ("completed", result),
            Err(why) => ("failed", why),
        };
        let mut outcome = Outcome {
            task: text(&current.task["id"]).into(),
            title: text(&current.task["metadata"]["title"]).into(),
            dispatch: text(&current.task["dispatch"]["id"]).into(),
            revision: current.revision,
            status: status.into(),
            report: result,
            file: None,
        };
        log::info!("task {} is done: {status}", outcome.task);
        if outcome.report.trim().is_empty() {
            outcome.report = "(no text)".into();
        }
        (outcome.report, outcome.file) = fit(&self.root, &outcome.dispatch, outcome.report);
        if let Err(error) = file::save(&unsent(&self.root), &json!(outcome)) {
            log::error!("the result is lost if the worker ends before it is reported: {error}");
        }
        if !self.registered {
            log::warn!(
                "the result of task {} waits until the Host is there",
                outcome.task
            );
        }
        self.unsent = Some(outcome);
    }

    /// Report what is finished. The Host takes the same report twice as one, so this can be repeated when it
    /// is unknown whether it has arrived.
    fn deliver(&mut self) -> Result<(), LinkError> {
        let Some(outcome) = &mut self.unsent else {
            return Ok(());
        };
        let mut args = json!({
            "taskId": outcome.task,
            "dispatchId": outcome.dispatch,
            "status": outcome.status,
            "report": outcome.report,
            "expectedRevision": outcome.revision,
        });
        if let Some(file) = &outcome.file {
            args["result_uri"] = file.to_string_lossy().into();
        }
        match self.session.call("report_task", args) {
            Ok(_) => {
                log::info!("task {} is reported", outcome.task);
                self.modules.tell(Event::Task(nexus_module::Task {
                    id: outcome.task.clone(),
                    title: outcome.title.clone(),
                    status: outcome.status.clone(),
                    report: outcome.report.clone(),
                }));
            }
            Err(error) if refusal(&error) => {
                // The answer to an earlier report may have been lost, and with it the revision.
                let args = json!({"taskId": outcome.task});
                let task = match self.session.call("get_task", args) {
                    Err(error) if !refusal(&error) => return Err(error),
                    task => task.unwrap_or_default(),
                };
                let dispatch = &task["dispatch"];
                let revision = dispatch["revision"].as_u64();
                if text(&task["status"]) == "running"
                    && text(&dispatch["id"]) == outcome.dispatch
                    && let Some(revision) = revision.filter(|it| *it != outcome.revision)
                {
                    outcome.revision = revision;
                    return self.deliver();
                }
                // It was cancelled or has expired since the last look.
                log::warn!("the result of task {} is dropped: {error}", outcome.task);
                self.refused.insert(outcome.dispatch.clone());
            }
            Err(error) => return Err(error),
        }
        self.unsent = None;
        if let Err(error) = fs::remove_file(unsent(&self.root)) {
            log::warn!("{}: {error}", unsent(&self.root).display());
        }
        Ok(())
    }
}

fn unsent(root: &Path) -> PathBuf {
    root.join("unsent-result.json")
}

/// The beginning of a report that is too long for the Host, and the file with the whole.
fn fit(root: &Path, dispatch: &str, report: String) -> (String, Option<PathBuf>) {
    if report.chars().count() <= REPORT {
        return (report, None);
    }
    let results = root.join("results");
    let file = results.join(format!("{dispatch}.txt"));
    let written = fs::create_dir_all(&results).and_then(|()| fs::write(&file, &report));
    let file = match written {
        Ok(()) => Some(file),
        Err(error) => {
            log::error!("only a part is reported: {}: {error}", file.display());
            None
        }
    };
    (report.chars().take(REPORT).collect(), file)
}

/// The number of a task for the work, from the ID of its dispatch, which is a UUID. Zero for none.
fn number(dispatch: &str) -> u64 {
    let digits = dispatch.replace('-', "");
    u128::from_str_radix(&digits, 16).map_or(0, |number| number as u64)
}
