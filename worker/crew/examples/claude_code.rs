//! Give tasks to Claude Code as Mr Six does, one line each, and follow it in the terminal. While it works,
//! a line is an answer or an addition, and `stop` cancels the task:
//!
//! `cargo run -p nexus-crew --example claude_code -- <folder> [model]`

use nexus_core::{Cancel, Contact, Error, Standing, Worker};
use nexus_crew::{ClaudeHelper, Look};
use std::{
    io::stdin,
    sync::{
        Arc, Mutex,
        mpsc::{Receiver, channel},
    },
    thread,
};

/// The log goes to the standard error, without what a task is about.
struct Errors;

impl log::Log for Errors {
    fn enabled(&self, metadata: &log::Metadata) -> bool {
        metadata.target().starts_with("nexus")
    }
    fn log(&self, record: &log::Record) {
        if self.enabled(record.metadata()) {
            let source = record.target().trim_start_matches("nexus_");
            eprintln!("{:5} {source}: {}", record.level(), record.args());
        }
    }
    fn flush(&self) {}
}

struct Terminal<'a>(&'a Receiver<String>, Cancel, String);

impl Contact for Terminal<'_> {
    fn progress(&mut self, text: String) {
        println!("  {text}");
    }
    fn stands(&mut self, standing: Standing) {
        println!("  [{standing:?}]");
    }
    fn note(&mut self, text: String) {
        println!("  | {}", text.replace('\n', "\n  | "));
    }
    fn added(&mut self) -> Option<String> {
        let line = self.0.try_recv().ok()?;
        if line == "stop" {
            self.1.cancel();
            return None;
        }
        Some(line)
    }
    fn heard(&self) -> &str {
        &self.2
    }
}

fn main() -> Result<(), Error> {
    let _ = log::set_logger(&Errors);
    log::set_max_level(log::LevelFilter::Debug);
    let mut arguments = std::env::args().skip(1);
    let helper = ClaudeHelper {
        folder: arguments.next().ok_or("which folder?")?.into(),
        look: Look::default(),
        model: Arc::new(Mutex::new(arguments.next().unwrap_or_default())),
        him: Mutex::default(),
    };
    let (sender, lines) = channel();
    thread::spawn(move || {
        for line in stdin().lines().map_while(Result::ok) {
            if sender.send(line).is_err() {
                break;
            }
        }
    });
    while let Ok(task) = lines.recv() {
        let cancel = Cancel::default();
        let mut terminal = Terminal(&lines, cancel.clone(), task.clone());
        match helper.run(&task, &cancel, &mut terminal) {
            Ok(text) => println!("done: {text}"),
            Err(error) => println!("failed: {error}"),
        }
    }
    Ok(())
}
