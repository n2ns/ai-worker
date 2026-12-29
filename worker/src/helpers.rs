//! Those who really do the tasks, as the user has set them up: the built-in worker with its model, its
//! tools, servers and skills, or Claude Code.
//!
//! The settings are the user's, and shared with the client. They are read again for every task, so a change
//! counts from the next one on. Which model works is only what they say.

use crate::{own_rules::Current, work::Work};
use nexus_core::{
    Brain, Cancel, Contact, Delta, Message, NotBegun, Role, Toolbox, Worker, name::Name,
};
use nexus_crew::{Builtin, ClaudeHelper, Hands, Look, saved};
use nexus_language::tr;
use nexus_mcp::{Servers, Status};
use nexus_settings::{Config, Provider, RulesFile, SignIns};
use nexus_skills::Skills;
use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    thread,
    time::{Duration, Instant},
};

/// What the built-in worker may not do.
const PERMISSIONS: &str = "permissions.json";
/// The folders of the settings of this project and of mr-six, which has keys in there as well.
const SETTINGS: [&str; 2] = ["nexus", "mr-six"];
/// How long a task waits for servers with tools that are still connecting. Later ones come while it works.
const CONNECTING: Duration = Duration::from_secs(10);
/// How long the programs of a task may take to end with this one.
const GOODBYE: Duration = Duration::from_secs(4);
const LOOK: Duration = Duration::from_millis(50);

/// The models to ask, in the order of the user, and the brain that was made from them.
type Made = Mutex<Option<(Vec<Provider>, Arc<dyn Brain>)>>;

pub struct Helpers {
    config: Mutex<Config>,
    settings: PathBuf,
    /// What the built-in worker has done of the open task.
    progress: PathBuf,
    works: Made,
    talks: Made,
    /// That of the built-in worker for the next task.
    brain: Arc<Mutex<Option<Arc<dyn Brain>>>>,
    builtin: Builtin,
    claude_code: ClaudeHelper,
    servers: Servers,
    skills: Skills,
    /// The program ends, so no module gets an answer any more.
    over: Cancel,
}

impl Helpers {
    /// `root` is for the state of this program.
    pub fn new(root: &Path) -> Result<Self, String> {
        let settings = Config::path().map_err(|error| error.to_string())?;
        let desk = desk().ok_or("there is no folder for the work")?;
        let servers = Servers::new(SignIns::of(&settings));
        let skills = Skills::new(vec![settings.with_file_name("skills")]);
        let beside = |name: &str| settings.with_file_name(name);
        let usual = dirs::config_dir().into_iter();
        let usual = usual.flat_map(|folder| SETTINGS.map(|name| folder.join(name)));
        let own = settings.parent().map(PathBuf::from);
        let secrets = own.into_iter().chain(usual).collect();
        let hands = Hands::new(desk.clone(), secrets, Some(beside(PERMISSIONS)));
        let toolboxes: Vec<Arc<dyn Toolbox>> = vec![
            Arc::new(servers.clone()),
            Arc::new(skills.clone()),
            Arc::new(hands),
        ];
        let (brain, progress) = (Arc::<Mutex<_>>::default(), root.join("progress"));
        let builtin = Builtin {
            brain: brain.clone(),
            toolboxes,
            rules: Arc::new(Current::new(RulesFile::new(beside("rules.md")))),
            hooks: Some((beside("hooks.json"), desk.clone())),
            permissions: Some((beside(PERMISSIONS), desk.clone())),
            saved: Some(progress.clone()),
        };
        let claude_code = ClaudeHelper {
            folder: desk,
            look: Look::default(),
            model: Arc::default(),
            him: Mutex::default(),
        };
        let helpers = Self {
            config: Mutex::default(),
            settings,
            progress,
            works: Made::default(),
            talks: Made::default(),
            brain,
            builtin,
            claude_code,
            servers,
            skills,
            over: Cancel::default(),
        };
        // The servers can connect until the first task comes, which reads the settings again.
        if let Err(why) = helpers.settings() {
            log::warn!("{why}");
        }
        Ok(helpers)
    }

    /// Read the settings again and use them from now on.
    fn settings(&self) -> Result<Config, String> {
        let mut now = self.config.lock().unwrap();
        let config = now
            .reload()
            .map_err(|error| tr!("读不了设置：{error}", "Cannot read the settings: {error}"))?;
        now.clone_from(&config);
        if let Some(language) = config.language {
            language.select();
        }
        nexus_parts::space_requests(config.request_gap());
        self.servers.set(config.tool_servers.clone());
        self.skills.turn_off(config.skills_off.clone());
        let model = &self.claude_code.model;
        model.lock().unwrap().clone_from(&config.worker_model);
        let name = config.name.as_deref().map(Name::new);
        *self.claude_code.him.lock().unwrap() = name.and_then(Result::ok).unwrap_or_default();
        Ok(config)
    }

    fn connect(&self, cancel: &Cancel) {
        let begin = Instant::now();
        let connecting = || {
            let status = self.servers.status();
            status.values().any(|status| *status == Status::Connecting)
        };
        while connecting() && begin.elapsed() < CONNECTING && !cancel.cancelled() {
            thread::sleep(LOOK);
        }
    }

    fn work(
        &self,
        config: &Config,
        brief: &str,
        again: bool,
        cancel: &Cancel,
        contact: &mut dyn Contact,
    ) -> Result<String, String> {
        // One task at a time, so the progress of any other is of no use any more.
        saved::keep(&self.progress, &[contact.number()]);
        let brief = if again {
            self::again(brief)
        } else {
            brief.into()
        };
        let mut asked = Vec::new();
        let worker: &dyn Worker = if config.worker_claude {
            log::info!("Claude Code does the task");
            &self.claude_code
        } else {
            let line = config.task_line();
            let not_asked = config.task_view().not_asked(&line);
            let name = |one: &Provider| format!("{} {}", one.name, one.model);
            asked = line.iter().map(name).collect();
            let brain = brain(&self.works, line, not_asked)?;
            *self.brain.lock().unwrap() = Some(brain.ok_or_else(|| {
                let path = self.settings.display();
                tr!(
                    "还没有设好能用的干活模型，任务没有开始。请在设置里选好模型、填好密钥，再重新派。设置文件：{path}",
                    "No model for the work is set up, so the task has not begun. Choose one in the settings with its key, and assign the task again. The settings file is {path}"
                )
            })?);
            self.connect(cancel);
            &self.builtin
        };
        worker.run(&brief, cancel, contact).map_err(|error| {
            // The failure of a connection does not say whose it is.
            if !error.is::<NotBegun>() || asked.is_empty() {
                return error.to_string();
            }
            let asked = asked.join(", ");
            tr!(
                "{error}\n\n用的干活模型：{asked}",
                "{error}\n\nThe model for the work: {asked}"
            )
        })
    }
}

impl Work for Helpers {
    fn run(
        &self,
        brief: &str,
        again: bool,
        cancel: &Cancel,
        contact: &mut dyn Contact,
    ) -> Result<String, String> {
        self.work(&self.settings()?, brief, again, cancel, contact)
    }

    fn ask(&self, instructions: &str, text: &str) -> Result<String, String> {
        let config = self.settings()?;
        let line = config.line().into_iter();
        let line: Vec<_> = line.map(|(_, provider)| provider.clone()).collect();
        let not_asked = config.not_asked(&line);
        let brain = brain(&self.talks, line, not_asked)?;
        let brain = brain.ok_or_else(|| {
            tr!(
                "还没有设好能用的聊天模型",
                "No model for the conversation is set up"
            )
        })?;
        let message = |role, content: &str| Message {
            role,
            content: content.into(),
            tool: None,
            images: Vec::new(),
            joined: false,
        };
        let messages = [
            message(Role::System, instructions),
            message(Role::User, text),
        ];
        let mut answer = String::new();
        let result = brain.answer_behind(&messages, &[], &self.over, &mut |delta| {
            if let Delta::Text(more) = delta {
                answer.push_str(&more);
            }
        });
        if self.over.cancelled() {
            return Err("the program ends".into());
        }
        result.map_err(|error| error.to_string())?;
        Ok(answer)
    }

    fn end(&self) {
        self.over.cancel();
        if !nexus_crew::all_ended(GOODBYE) {
            log::warn!("not all programs that a task has started have ended");
        }
        self.servers.end();
    }
}

/// The brain for these models, the one from before if they are the same: it knows who has just failed.
/// None without a model.
fn brain(
    made: &Made,
    line: Vec<Provider>,
    not_asked: String,
) -> Result<Option<Arc<dyn Brain>>, String> {
    let mut made = made.lock().unwrap();
    if line.is_empty() {
        log::warn!("there is no model to ask: {not_asked}");
        *made = None;
    } else if made.as_ref().is_none_or(|(before, _)| *before != line) {
        let brain = nexus_parts::brain(line.clone(), not_asked, |_| {});
        *made = Some((line, brain.map_err(|error| error.to_string())?));
    }
    Ok(made.as_ref().map(|(_, brain)| brain.clone()))
}

/// What a task that was interrupted begins with.
fn again(brief: &str) -> String {
    format!(
        "{brief}\n\n（这件任务上次做到一半，程序退出了。先看已经做到哪一步，只做剩下的，做过的不要重做。）"
    )
}

/// Where the built-in worker and Claude Code work and leave new files, unless a task says otherwise. It does
/// not go with `NEXUS_CONFIG`, because keys can be beside the settings there.
fn desk() -> Option<PathBuf> {
    // Elsewhere, the system asks the user before a program may look into the documents.
    let documents = dirs::document_dir().filter(|_| cfg!(windows));
    desk_in(documents, dirs::data_dir())
}

/// The user finds new files among the documents, but Explorer hides the folder for the data of programs.
/// `cmd` cannot work in a network folder, where a company can keep the documents.
fn desk_in(documents: Option<PathBuf>, data: Option<PathBuf>) -> Option<PathBuf> {
    let local = |folder: &PathBuf| !folder.to_string_lossy().starts_with(r"\\");
    match documents.filter(local) {
        Some(documents) => Some(documents.join("Nexus")),
        None => Some(data?.join("nexus").join("work")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_files_are_where_the_user_finds_them() {
        let data = || Some(PathBuf::from("data"));
        let desk = |documents: &str| desk_in(Some(documents.into()), data()).unwrap();
        assert_eq!(desk("documents"), PathBuf::from("documents").join("Nexus"));
        let hidden = PathBuf::from("data").join("nexus").join("work");
        assert_eq!(desk(r"\\server\documents"), hidden);
        assert_eq!(desk_in(None, data()), Some(hidden));
    }
}
