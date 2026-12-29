//! What other sessions write to this one: they add something to a task, or answer its question.
//!
//! The Host hands a message out once. So what no task has taken yet is kept in a file.

use crate::file;
use nexus_language::tr;
use nexus_link::{LinkError, Session};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

/// Of a task or of a dispatch, as the Host writes them to its assignee and its owner.
const REPORT: (&str, &str) = ("Task task_", ", dispatch ");
/// The most messages that the Host hands out at once.
const COUNT: usize = 50;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Letter {
    pub id: String,
    pub from: String,
    pub text: String,
    /// The sender waits for an answer.
    pub reply: bool,
}

/// What a task takes between two steps. Whatever is taken is gone from here.
pub type Added = Arc<Mutex<Vec<Letter>>>;

pub struct Letters {
    file: PathBuf,
    /// Those that no task has taken yet, also the ones in `added`.
    open: Vec<Letter>,
}

impl Letters {
    pub fn load(root: &Path) -> Result<Self, String> {
        let file = root.join("letters.json");
        let open = file::load(&file)?.unwrap_or_default();
        Ok(Self { file, open })
    }

    fn save(&self) {
        if let Err(error) = file::save(&self.file, &json!(self.open)) {
            log::error!("messages are lost if the worker ends before a task has them: {error}");
        }
    }

    fn put(&mut self, letters: Vec<Letter>) {
        let before = self.open.len();
        for letter in letters {
            let known = self.open.iter().any(|open| open.id == letter.id);
            // The task itself is in the list of the Host.
            let report = letter.text.starts_with(REPORT.0) && letter.text.contains(REPORT.1);
            if !known && !report {
                self.open.push(letter);
            }
        }
        if self.open.len() > before {
            self.save();
        }
    }

    /// Take over what is in a text that the Host has made for a model.
    pub fn told(&mut self, text: &str) {
        self.put(within(text));
    }

    /// Ask the Host for what it has not told.
    pub fn fetch(&mut self, session: &Session) -> Result<(), LinkError> {
        loop {
            let mut got = session.call("read", json!({"count": COUNT}))?;
            let messages = got["messages"].take();
            let direct = messages.as_array().into_iter().flatten();
            let direct = direct.filter(|message| message["kind"] == "direct");
            let text = |value: &Value| value.as_str().unwrap_or_default().to_owned();
            let letter = |message: &Value| Letter {
                id: text(&message["messageId"]),
                from: text(&message["from"]["id"]),
                text: text(&message["text"]),
                reply: message["expectsReply"] == true,
            };
            self.put(direct.map(letter).collect());
            if got["remaining"].as_i64().unwrap_or_default() <= 0 {
                return Ok(());
            }
        }
    }

    /// Hand those for this task to it, each once. `given` is what it has got until now.
    pub fn give(&self, task: &str, owner: &str, given: &mut Vec<String>, added: &Added) {
        for letter in &self.open {
            if !given.contains(&letter.id) && belongs(letter, task, owner) {
                log::info!("task {task} gets message {}", letter.id);
                given.push(letter.id.clone());
                added.lock().unwrap().push(letter.clone());
            }
        }
    }

    /// Forget those that the task has taken.
    pub fn taken(&mut self, given: &[String], added: &Added) {
        let waiting = added.lock().unwrap().clone();
        let before = self.open.len();
        self.open.retain(|letter| {
            !given.contains(&letter.id) || waiting.iter().any(|other| other.id == letter.id)
        });
        if self.open.len() < before {
            self.save();
        }
    }

    /// There is no task for them. Whoever waits for an answer gets to know that.
    pub fn refuse(&mut self, session: &Session) -> Result<(), LinkError> {
        while let Some(letter) = self.open.first() {
            log::warn!("no open task is there for message {}", letter.id);
            if letter.reply {
                let text = tr!(
                    "这里没有你派来的、还没做完的任务，这条消息没有做进任何任务。要我做事，请用 assign_task 派给我。",
                    "There is no open task of yours here, so nothing was done with this message. To have something done, hand it to me with assign_task."
                );
                // It needs no answer, so two such programs do not write to each other forever.
                let args = json!({"messageId": letter.id, "text": text, "expectsReply": false});
                match session.call("reply", args) {
                    Ok(_) => {}
                    Err(error @ LinkError::Refused { status: 400, .. }) => {
                        log::warn!("message {} gets no answer: {error}", letter.id);
                    }
                    Err(error) => return Err(error),
                }
            }
            self.open.remove(0);
            self.save();
        }
        Ok(())
    }
}

/// Whether a message is for this task: it names it, or it is from the session that has assigned it and
/// names no other one.
fn belongs(letter: &Letter, task: &str, owner: &str) -> bool {
    letter.text.contains(task) || (letter.from == owner && !letter.text.contains("task_"))
}

/// The messages in a text of the Host for a model, see `messageHeader` in contract/hook.json. One that is
/// cut is left out, because the Host still has it to read.
fn within(mut text: &str) -> Vec<Letter> {
    const HEADER: &str = "--- Message ";
    let mut letters = Vec::new();
    while let Some(at) = text.find(HEADER) {
        let line = &text[at + HEADER.len()..];
        text = line;
        let (header, rest) = line.split_once('\n').unwrap_or((line, ""));
        let Some((id, from)) = header.split_once(" from ") else {
            continue;
        };
        // `<name> (<session>) at <time> ---`, where the name can have brackets as well.
        let from = from.rsplit_once(") at ").map(|(from, _)| from);
        let Some((_, from)) = from.and_then(|from| from.rsplit_once(" (")) else {
            continue;
        };
        let Some((mut body, after)) = rest.split_once(&format!("\n--- End of message {id} ---"))
        else {
            continue;
        };
        text = after;
        if let Some((first, rest)) = body.split_once('\n')
            && first.starts_with("This answers your ")
        {
            body = rest;
        }
        let last = body.lines().next_back().unwrap_or_default();
        if last.starts_with("[Cut at ") && last.ends_with("read returns the whole message.]") {
            continue;
        }
        let next = after.trim_start_matches('\n').lines().next();
        letters.push(Letter {
            id: id.into(),
            from: from.into(),
            text: body.into(),
            reply: next.is_some_and(|next| next.contains(&format!("(messageId {id};"))),
        });
    }
    letters
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_the_messages_in_a_text_of_the_host() {
        let text = "[n2n-nexus] 3 new direct messages:\n\
            --- Message 1 from a (b) @ c (mr-six:asker) at 2026-12-29 10:00 ---\n\
            This answers your message 0.\none\ntwo\n--- End of message 1 ---\n\
            Answer it with reply (messageId 1; expectsReply false for a result, true for a question).\n\
            --- Message 2 from a (claude:x) at 2026-12-29 10:01 ---\n\
            long\n[Cut at 4 of 9 characters; read returns the whole message.]\n--- End of message 2 ---\n\
            --- Message 3 from a (claude:x) at 2026-12-29 10:01 ---\n\
            three\n--- End of message 3 ---\n(no reply needed)";
        let letter = |id: &str, from: &str, text: &str, reply| Letter {
            id: id.into(),
            from: from.into(),
            text: text.into(),
            reply,
        };
        assert_eq!(
            within(text),
            [
                letter("1", "mr-six:asker", "one\ntwo", true),
                letter("3", "claude:x", "three", false)
            ]
        );
    }

    #[test]
    fn a_message_is_for_the_task_it_names_or_that_of_its_sender() {
        let belongs = |from: &str, text: &str| {
            let letter = Letter {
                id: "1".into(),
                from: from.into(),
                text: text.into(),
                reply: true,
            };
            super::belongs(&letter, "task_1_a", "owner")
        };
        assert!(belongs("owner", "also in blue"));
        assert!(belongs("somebody", "task_1_a: also in blue"));
        assert!(!belongs("somebody", "are you there?"));
        assert!(!belongs("owner", "this is for task_2_b"));
    }
}
