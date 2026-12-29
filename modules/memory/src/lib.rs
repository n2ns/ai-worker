//! Long-term memory: what the user has said before, and what is worth remembering of it.
//!
//! The Host has the notes ([`keys`]), a copy in memory finds those that fit the words of the user
//! ([`notes`], [`search`]), and a thread of its own makes new ones of the conversation ([`distill`]).

mod distill;
mod filter;
mod keys;
mod notes;
mod search;

use chrono::{DateTime, Local};
use distill::{Distiller, PACE, Pace};
use filter::{clean_note, looks_secret};
use nexus_core::{Exchange, Note, Recall, own_rules::NoRules, told};
use nexus_language::tr;
use nexus_module::{
    Button, Call, Command, Context, Error, Event, Loader, Module, Page, Plugin, Row,
};
use notes::Notes;
use serde_json::{Value, json};
use std::collections::BTreeMap;

pub const MEMORY: Plugin = Plugin {
    name: "memory",
    loader: Loader::Client,
    start: |context| start(context, PACE),
};

struct Memory {
    context: Context,
    /// The notes of the Host, as far as this client knows, also those of earlier eras.
    stored: BTreeMap<String, Value>,
    /// None until the Host has told it.
    era: Option<String>,
    /// Those of this era, to find them.
    notes: Notes,
    page: Page,
    distiller: Distiller,
}

fn start(context: Context, pace: Pace) -> Result<Box<dyn Module>, Error> {
    context.watch(keys::ERA)?;
    context.watch(keys::NOTE)?;
    let mut memory = Memory {
        distiller: Distiller::start(context.clone(), pace)?,
        context,
        stored: BTreeMap::new(),
        era: None,
        notes: Notes::new()?,
        page: Page::default(),
    };
    memory.show()?;
    Ok(Box::new(memory))
}

fn text<'a>(call: &'a Call, name: &str) -> Result<&'a str, Error> {
    let text = call.arguments[name].as_str().map(str::trim);
    let text = text.filter(|text| !text.is_empty());
    text.ok_or_else(|| format!("{name} is missing").into())
}

impl Memory {
    fn remember(&mut self, text: &str) -> Result<String, Error> {
        if looks_secret(text) {
            return Err("这里面像是有密钥或口令，不能记。".into());
        }
        let era = keys::era(&self.context)?;
        let note = keys::note(clean_note(text), keys::now());
        let key = keys::note_key(&era, note.id);
        if self.context.get(&key)?.is_some() {
            return Ok(format!("早就记着了：{}", note.text));
        }
        let value = keys::note_value(&note);
        self.context.put(&key, value.clone())?;
        // Do not wait until the Host tells it.
        self.stored.insert(key, value);
        if self.era.as_ref() == Some(&era) {
            self.notes.add(&note)?;
        } else {
            self.enter(era)?;
        }
        self.show()?;
        Ok(format!("记下了：{}", note.text))
    }

    fn forget(&mut self, text: &str) -> Result<String, Error> {
        let mut found = self.notes.containing(text)?;
        if let Some(exact) = found.iter().position(|note| note.text == text) {
            found = vec![found.swap_remove(exact)];
        }
        let note = match &found[..] {
            [note] => note,
            _ => {
                if found.is_empty() {
                    found = self.notes.search(text)?;
                }
                found.truncate(10);
                let texts = found.iter().map(|note| format!("\n- {}", note.text));
                let texts: String = texts.collect();
                return Err(match &*texts {
                    "" => "没有记过这样的事。".into(),
                    _ => format!("还没忘掉。要忘掉哪一条，就用它的原文再调用一次：{texts}").into(),
                });
            }
        };
        let era = self.era.as_deref().unwrap_or(keys::FIRST);
        let key = keys::note_key(era, note.id);
        self.context.delete(&key)?;
        self.stored.remove(&key);
        self.notes.remove(note.id)?;
        let told = format!("忘掉了：{}", note.text);
        self.show()?;
        Ok(told)
    }

    fn clear(&mut self) -> Result<String, Error> {
        let era = format!("{:016x}", keys::random());
        self.context.put(keys::ERA, json!(era))?;
        self.enter(era)?;
        Ok("记住的事全部清空了。".into())
    }

    /// Only what is of this era counts from now on.
    fn enter(&mut self, era: String) -> Result<(), Error> {
        let known = self.era.replace(era);
        if known != self.era {
            self.load()?;
            self.distiller.sweep();
        }
        Ok(())
    }

    /// Find those that are stored.
    fn load(&mut self) -> Result<(), Error> {
        let era = self.era.as_deref().unwrap_or(keys::FIRST);
        let read = |(key, value): (&String, &Value)| keys::read_note(era, key, value);
        let notes: Vec<Note> = self.stored.iter().filter_map(read).collect();
        self.notes.replace(&notes)?;
        self.show()
    }

    fn changed(&mut self, prefix: &str, change: &nexus_module::Change) -> Result<(), Error> {
        use nexus_module::Change;
        if prefix == keys::ERA {
            let mut value = BTreeMap::new();
            change.apply(&mut value);
            return self.enter(keys::era_of(value.get(keys::ERA)));
        }
        let era = self.era.as_deref().unwrap_or(keys::FIRST);
        match change {
            Change::All(items) => {
                // The same again after each new connection.
                if self
                    .stored
                    .iter()
                    .eq(items.iter().map(|(key, value)| (key, value)))
                {
                    return Ok(());
                }
                change.apply(&mut self.stored);
                return self.load();
            }
            Change::Put { key, value } => {
                if self.stored.get(key) == Some(value) {
                    return Ok(());
                }
                if let Some(note) = keys::read_note(era, key, value) {
                    self.notes.add(&note)?;
                }
            }
            Change::Deleted { key } => {
                let old = self.stored.get(key);
                let Some(note) = old.and_then(|value| keys::read_note(era, key, value)) else {
                    self.stored.remove(key);
                    return Ok(());
                };
                self.notes.remove(note.id)?;
            }
        }
        change.apply(&mut self.stored);
        self.show()
    }

    /// Bring the page up to date.
    fn show(&mut self) -> Result<(), Error> {
        let row = |note: Note| {
            let time = DateTime::from_timestamp(note.time, 0);
            let time = time.map(|time| time.with_timezone(&Local).format("%Y-%m-%d %H:%M"));
            let forget = Button {
                text: tr!("忘掉", "Forget"),
                command: "forget".into(),
                arguments: json!({"text": note.text}),
            };
            Row {
                text: note.text,
                buttons: vec![forget],
                detail: time.map(|time| time.to_string()).unwrap_or_default(),
            }
        };
        let rows: Vec<Row> = self.notes.notes()?.into_iter().map(row).collect();
        let clear = Button {
            text: tr!("全部清空", "Clear all"),
            command: "clear".into(),
            arguments: json!({}),
        };
        self.page = Page {
            title: tr!("记忆", "Memory"),
            buttons: if rows.is_empty() { vec![] } else { vec![clear] },
            rows,
        };
        Ok(())
    }
}

impl Module for Memory {
    fn commands(&self) -> Vec<Command> {
        let command = |name: &str, description: &str, argument: Option<&str>| {
            let properties = argument.map_or(
                json!({}),
                |about| json!({"text": {"type": "string", "description": about}}),
            );
            let required = argument.map_or(json!([]), |_| json!(["text"]));
            Command {
                name: name.into(),
                description: description.into(),
                parameters: json!({
                    "type": "object",
                    "properties": properties,
                    "required": required,
                }),
                ..Command::default()
            }
        };
        vec![
            command(
                "remember",
                "长期记住关于用户的一件事。只在用户明确让你记住时调用；平时聊到的会自动整理，不用调用。",
                Some("要记的事，一句简短的中文，例如：用户不吃香菜"),
            ),
            command(
                "forget",
                "忘掉记住的一件事。只在用户明确让你忘掉时调用。",
                Some("要忘掉的那一条的原文，或者里面的几个字"),
            ),
            command(
                "clear",
                "忘掉记住的所有事，不能恢复。只在用户明确要求全部清空时调用；只忘一件用 forget。",
                None,
            ),
        ]
    }

    fn call(&mut self, call: &Call) -> Result<String, Error> {
        match &*call.command {
            "remember" => self.remember(text(call, "text")?),
            "forget" => self.forget(text(call, "text")?),
            "clear" => self.clear(),
            other => Err(format!("there is no command {other}").into()),
        }
    }

    fn background(&mut self, words: &str) -> Option<String> {
        let told = told::told(&NoRules, Some(&self.notes), words);
        let told = told.trim();
        (!told.is_empty()).then(|| told.into())
    }

    fn list(&self) -> Option<Page> {
        Some(self.page.clone())
    }

    fn event(&mut self, event: &Event) {
        match event {
            Event::Exchange { user, assistant } => {
                let (user, assistant) = (user.trim(), assistant.trim());
                let empty = user.is_empty() || assistant.is_empty();
                if !empty && !looks_secret(user) && !looks_secret(assistant) {
                    let talk = Exchange {
                        time: keys::now(),
                        user: user.into(),
                        assistant: assistant.into(),
                    };
                    self.distiller.add(self.era.clone(), talk);
                }
            }
            Event::Connected => self.distiller.sweep(),
            Event::Data { prefix, change } => {
                if let Err(error) = self.changed(prefix, change) {
                    log::error!("cannot bring the notes up to date: {error}");
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests;
