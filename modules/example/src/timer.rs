//! Says something or hands out a task after some time, also while the client is closed.

use nexus_module::{Call, Command, Context, Error, Event, Loader, Module, Page, Plugin, Row};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    time::{SystemTime, UNIX_EPOCH},
};

pub const TIMER: Plugin = Plugin {
    name: "example-timer",
    loader: Loader::Worker,
    start,
};

struct Timer {
    context: Context,
    /// The time in milliseconds since 1970, with what is due then.
    timers: BTreeMap<String, Value>,
}

fn start(context: Context) -> Result<Box<dyn Module>, Error> {
    context.watch("")?;
    Ok(Box::new(Timer {
        context,
        timers: BTreeMap::new(),
    }))
}

fn now() -> u64 {
    let time = SystemTime::now().duration_since(UNIX_EPOCH);
    time.unwrap_or_default().as_millis() as u64
}

impl Timer {
    fn ring(&mut self) -> Result<(), Error> {
        let now = now();
        let due = |key: &String| key.parse().is_ok_and(|time: u64| time <= now);
        while let Some((key, timer)) = self.timers.first_key_value().filter(|(key, _)| due(key)) {
            let text = timer["text"].as_str().unwrap_or_default();
            if timer["task"] == true {
                if let Err(error) = self.context.assign(None, text, text) {
                    // Trying again would hold up the other timers.
                    let text = format!("The task “{text}” could not be handed out: {error}");
                    self.context.say(&text)?;
                }
            } else {
                self.context.say(text)?;
            }
            // Not only in the Host, which tells about it later than the next look at the clock.
            let key = key.clone();
            self.timers.remove(&key);
            self.context.delete(&key)?;
        }
        Ok(())
    }
}

impl Module for Timer {
    fn commands(&self) -> Vec<Command> {
        vec![Command {
            name: "set".into(),
            description: "Say this text after some seconds, or hand it out as a task then.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "text": {"type": "string"},
                    "seconds": {"type": "integer"},
                    "task": {"type": "boolean"},
                },
                "required": ["text", "seconds"],
            }),
            ..Command::default()
        }]
    }

    fn call(&mut self, call: &Call) -> Result<String, Error> {
        let Value::String(text) = &call.arguments["text"] else {
            return Err("text is missing".into());
        };
        let seconds = call.arguments["seconds"].as_u64();
        let mut time = now() + seconds.ok_or("seconds is missing")? * 1000;
        while self.timers.contains_key(&time.to_string()) {
            time += 1;
        }
        let timer = json!({"text": text, "task": call.arguments["task"] == true});
        self.context.put(&time.to_string(), timer.clone())?;
        self.timers.insert(time.to_string(), timer);
        Ok("The timer is set.".into())
    }

    fn background(&mut self, _words: &str) -> Option<String> {
        let count = self.timers.len();
        (count > 0).then(|| format!("Timers that are set: {count}"))
    }

    fn list(&self) -> Option<Page> {
        let row = |timer: &Value| Row {
            text: timer["text"].as_str().unwrap_or_default().into(),
            ..Row::default()
        };
        Some(Page {
            title: "Timers".into(),
            rows: self.timers.values().map(row).collect(),
            ..Page::default()
        })
    }

    fn event(&mut self, event: &Event) {
        let result = match event {
            Event::Data { change, .. } => {
                change.apply(&mut self.timers);
                Ok(())
            }
            Event::Tick => self.ring(),
            Event::Task(task) => {
                let text = format!("The task “{}” is now {}.", task.title, task.status);
                self.context.say(&text).map(drop)
            }
            _ => Ok(()),
        };
        if let Err(error) = result {
            log::warn!("the timer goes on with the next event: {error}");
        }
    }
}
