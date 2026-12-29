//! Claude Code on this computer as one of those who help Mr Six with whatever the user wants.

use crate::{
    channel,
    claude_code::ClaudeCode,
    program::{Look, claude},
};
use nexus_core::{Cancel, Contact, Error, Helper, Host, NotBegun, Worker, name::Name};
use nexus_language::tr;
use serde_json::json;
use std::{
    path::PathBuf,
    sync::{Arc, Mutex},
};

/// Its name for the user and the brain.
pub const CLAUDE_CODE: &str = "Claude Code";
/// How many tasks it does at the same time.
const PLACES: usize = 3;

const ROLE: &str = "\
You help Mr Six, a voice assistant, with what the user wants done, such as looking something up, tidying \
up files, writing a text or doing something on a web page. Every task is a new conversation. The current \
directory is there for new files, unless the task names another place. Others may do other tasks there at \
the same time.";
const INSTRUCTIONS: &str = "\
Split the work up, do it or give it to \
subagents, and check the result before you say that it is done. The user has agreed already by asking, \
so begin at once, do everything that the task needs, and nothing beyond it.\n\
Nobody reads along. The user only hears what you send with the tools of the server nexus-worker:\n\
- report: what you are doing, in one short sentence. Only at the main steps of longer work.\n\
- ask_user: one question, and it waits for the answer. Only for what nobody but the user can decide. \
Settle everything else yourself. First do everything that does not depend on the answer, because the \
user may answer much later. The answer can also hold something new that the user wants.\n\
- finish: the result. What it says aloud is a single sentence of at most 60 characters without a line \
break, with what matters most first. Everything else goes to its details. Call it once, when all is done or cannot be done, and then end your turn without \
another word.\n\
All of it is spoken aloud, so write short spoken Chinese without Markdown, paths or code.\n\
The task comes from speech recognition, so names, paths and numbers can be wrong. Compare them with what \
is really there. If they do not fit and a wrong guess could not be undone, ask. If an action is refused, \
do not look for another way to do the same, but say what was not done. Do not leave anything running, \
unless that is the task.\n\
The rules of the user hold for the work. Where they say how to talk with the user, \
these instructions come first.";

/// Claude Code as the user has set it up, with their rules, hooks and MCP servers.
pub(crate) fn arguments(him: &Name) -> Vec<String> {
    let him = him.text();
    let instructions = format!("{ROLE} The user calls Mr Six “{him}”. {INSTRUCTIONS}");
    let server = json!({"mcpServers": {channel::SERVER: {
        // The user can take a day to answer.
        "type": "sdk", "name": channel::SERVER, "timeout": 86_400_000
    }}});
    let tools = channel::TOOLS.map(|tool| format!("mcp__{}__{tool}", channel::SERVER));
    #[rustfmt::skip]
    let arguments = [
        "--mcp-config", &server.to_string(),
        "--allowedTools", &tools.join(","),
        // It has `ask_user` instead, which reaches the user.
        "--disallowedTools", "AskUserQuestion",
        "--append-system-prompt", &instructions,
    ];
    arguments.map(Into::into).into()
}

pub struct ClaudeHelper {
    /// Where it works, which is made if it is not there.
    pub folder: PathBuf,
    /// Whether it is on this computer.
    pub look: Look,
    /// Empty for the usual one. A change counts from the next task on.
    pub model: Arc<Mutex<String>>,
    /// What the user calls Mr Six.
    pub him: Mutex<Name>,
}

impl ClaudeHelper {
    /// None while it cannot take a task.
    pub(crate) fn helper(&self) -> Option<Helper> {
        self.look.now().can_work().then(|| Helper {
            name: CLAUDE_CODE.into(),
            about: "works on this computer with its files, its commands, the web and the services that \
                    the user has set up for it"
                .into(),
            places: PLACES,
            named_only: false,
            himself: false,
            talks: false,
            client: Some("claude".into()),
            host: Some(Host::here()),
        })
    }
}

impl Worker for ClaudeHelper {
    fn run(&self, task: &str, cancel: &Cancel, contact: &mut dyn Contact) -> Result<String, Error> {
        // It is looked for before each task, so it can move while Mr Six runs.
        let program = claude().and_then(|path| path.into_os_string().into_string().ok());
        let program = program.ok_or_else(|| {
            NotBegun(tr!(
                "这台电脑上没有装 Claude Code。",
                "Claude Code is not installed on this computer."
            ))
        })?;
        let worker = ClaudeCode {
            folder: self.folder.clone(),
            program,
            model: self.model.clone(),
            him: self.him.lock().unwrap().clone(),
        };
        worker.run(task, cancel, contact)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn it_knows_what_the_user_calls_him() {
        let says = |name| arguments(&Name::new(name).unwrap()).pop().unwrap();
        assert!(says("小月亮").contains("calls Mr Six “小月亮”"));
        assert!(says("小月亮").ends_with(INSTRUCTIONS));
    }
}
