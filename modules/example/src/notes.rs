//! Notes facts about the user, and tells the chat model those that fit.

use nexus_module::{
    Button, Call, Change, Command, Context, Error, Event, Loader, Module, Page, Plugin, Row,
};
use serde_json::{Value, json};
use std::{collections::BTreeMap, thread};

pub const NOTES: Plugin = Plugin {
    name: "example-notes",
    loader: Loader::Client,
    start,
};

struct Notes {
    context: Context,
    /// A copy of the data, so that the background needs no Host.
    notes: BTreeMap<String, Value>,
    connected: bool,
}

fn start(context: Context) -> Result<Box<dyn Module>, Error> {
    context.watch("note/")?;
    Ok(Box::new(Notes {
        context,
        notes: BTreeMap::new(),
        connected: false,
    }))
}

/// Write down a new note. The copy gets it with [`Event::Data`].
fn add(context: &Context, text: &str) -> Result<String, Error> {
    let notes = context.list("note/")?;
    if notes.iter().any(|(_, note)| note == text) {
        return Ok("This was already noted.".into());
    }
    let last = notes.last().and_then(|(key, _)| key[5..].parse().ok());
    let number = last.unwrap_or(0u32) + 1;
    context.put(&format!("note/{number:06}"), json!(text))?;
    Ok(format!("Noted as number {number}."))
}

impl Module for Notes {
    fn commands(&self) -> Vec<Command> {
        vec![
            Command {
                name: "add".into(),
                description: "Note a fact about the user.".into(),
                parameters: json!({
                    "type": "object",
                    "properties": {"text": {"type": "string"}},
                    "required": ["text"],
                }),
                ..Command::default()
            },
            Command {
                name: "forget".into(),
                description: "Delete the note with this number.".into(),
                parameters: json!({
                    "type": "object",
                    "properties": {"number": {"type": "integer"}},
                    "required": ["number"],
                }),
                ..Command::default()
            },
        ]
    }

    fn call(&mut self, call: &Call) -> Result<String, Error> {
        if call.command == "add" {
            let text = call.arguments["text"].as_str().ok_or("text is missing")?;
            return add(&self.context, text);
        }
        let number = call.arguments["number"].as_u64();
        let key = format!("note/{:06}", number.ok_or("number is missing")?);
        let note = self.context.get(&key)?.ok_or("there is no such note")?;
        self.context.delete(&key)?;
        Ok(format!("Forgotten: {note}"))
    }

    fn background(&mut self, words: &str) -> Option<String> {
        let fits = |note: &&str| note.split(' ').any(|word| words.contains(word));
        let notes = self.notes.values().filter_map(Value::as_str);
        let mut lines: Vec<_> = notes.filter(fits).collect();
        if !self.connected {
            lines.push("(The notes may be old: the Host is not there.)");
        }
        (!lines.is_empty()).then(|| lines.join("\n"))
    }

    fn list(&self) -> Option<Page> {
        let row = |(key, note): (&String, &Value)| Row {
            text: note.as_str().unwrap_or_default().into(),
            detail: key[5..].into(),
            buttons: vec![Button {
                text: "Forget".into(),
                command: "forget".into(),
                arguments: json!({"number": key[5..].parse::<u32>().ok()}),
            }],
        };
        Some(Page {
            title: "Notes".into(),
            rows: self.notes.iter().map(row).collect(),
            ..Page::default()
        })
    }

    fn event(&mut self, event: &Event) {
        match event {
            Event::Data { change, .. } => Change::apply(change, &mut self.notes),
            Event::Connected => self.connected = true,
            Event::Disconnected => self.connected = false,
            Event::Exchange { user, .. } => {
                // The model is slow, and the background must not wait for it.
                let (context, user) = (self.context.clone(), user.clone());
                thread::spawn(move || {
                    let fact = context.ask("Answer only with a fact to note, or nothing.", &user);
                    match fact.map(|fact| fact.trim().to_string()) {
                        Ok(fact) if fact.is_empty() => {}
                        Ok(fact) => {
                            let _ = add(&context, &fact)
                                .inspect_err(|error| log::warn!("cannot note a fact: {error}"));
                        }
                        Err(error) => log::warn!("cannot ask for a fact: {error}"),
                    }
                });
            }
            _ => {}
        }
    }
}
