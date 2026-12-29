//! Runs a command of a hook or of the model to its end.

use crate::local::Process;
use std::{
    collections::VecDeque,
    io::{Read, Write},
    process::{Command, Stdio},
    sync::{Arc, Mutex, OnceLock},
    thread,
    time::{Duration, Instant},
};

/// How often to look for the end of a command and for a cancellation.
pub const LOOK: Duration = Duration::from_millis(20);
/// How long to wait for the rest of what a command has written, which something else may hold open.
const REST: Duration = Duration::from_millis(500);
/// The most bytes that are kept of the beginning of what a command writes, and of its end after that.
pub const MOST: usize = 1 << 20;

/// How a command has ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum End {
    /// By itself, with this code.
    Code(i32),
    Stopped,
    TooLong,
}

pub struct Answer {
    pub end: End,
    pub output: Text,
    pub errors: Text,
}

/// The beginning and the end of what was written, and how many bytes are missing in between.
#[derive(Debug, Default)]
pub struct Text {
    pub begin: Vec<u8>,
    pub end: VecDeque<u8>,
    pub missing: usize,
}

impl Text {
    fn add(&mut self, bytes: &[u8]) {
        let (first, rest) = bytes.split_at(bytes.len().min(MOST - self.begin.len()));
        self.begin.extend_from_slice(first);
        self.end.extend(rest);
        let more = self.end.len().saturating_sub(MOST);
        self.end.drain(..more);
        self.missing += more;
    }

    /// Everything that there is, as a text.
    pub fn all(self) -> String {
        let mut bytes = self.begin;
        if self.missing > 0 {
            bytes.extend_from_slice("\n……\n".as_bytes());
        }
        bytes.extend(self.end);
        String::from_utf8_lossy(&bytes).into_owned()
    }

    pub fn beginning(&self) -> String {
        String::from_utf8_lossy(&self.begin).into_owned()
    }
}

/// Run it with this input. After its own end, what it has left running stays, such as a program that it
/// has opened. Otherwise that ends as well. An error says why it cannot run.
pub fn run(
    command: &mut Command,
    input: String,
    limit: Duration,
    stop: &dyn Fn() -> bool,
) -> Result<Answer, String> {
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let begin = Instant::now();
    let mut process = Process::start(command).map_err(|error| format!("cannot start: {error}"))?;
    let child = process.child();
    if let Some(mut pipe) = child.stdin.take() {
        // It may never read it.
        thread::spawn(move || {
            let _ = pipe.write_all(input.as_bytes());
        });
    }
    let output = follow(child.stdout.take());
    let errors = follow(child.stderr.take());
    let end = loop {
        match process.child().try_wait() {
            Ok(Some(status)) => break End::Code(status.code().unwrap_or(-1)),
            Ok(None) if stop() => break End::Stopped,
            Ok(None) if begin.elapsed() >= limit => break End::TooLong,
            Ok(None) => thread::sleep(LOOK),
            Err(error) => return Err(format!("is lost: {error}")),
        }
    };
    if matches!(end, End::Code(_)) {
        process.finish();
    } else {
        process.hurry();
        drop(process);
    }
    Ok(Answer {
        end,
        output: rest(&output),
        errors: rest(&errors),
    })
}

type Followed = (Arc<Mutex<Text>>, Arc<OnceLock<()>>);

fn follow(pipe: Option<impl Read + Send + 'static>) -> Followed {
    let followed = Followed::default();
    let (text, ended) = followed.clone();
    thread::spawn(move || {
        let mut buffer = [0; 4096];
        if let Some(mut pipe) = pipe {
            // To its end, or the command would hang.
            while let Ok(count @ 1..) = pipe.read(&mut buffer) {
                text.lock().unwrap().add(&buffer[..count]);
            }
        }
        let _ = ended.set(());
    });
    followed
}

fn rest((text, ended): &Followed) -> Text {
    let begin = Instant::now();
    while ended.get().is_none() && begin.elapsed() < REST {
        thread::sleep(Duration::from_millis(5));
    }
    std::mem::take(&mut *text.lock().unwrap())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_the_beginning_and_the_end() {
        let mut text = Text::default();
        for byte in 0..5 {
            text.add(&vec![b'a' + byte; MOST / 2 + 1]);
        }
        assert_eq!(text.missing, 5 * (MOST / 2 + 1) - 2 * MOST);
        assert_eq!((text.begin.len(), text.end.len()), (MOST, MOST));
        let all = text.all();
        assert!(all.starts_with('a') && all.contains("\n……\n") && all.ends_with('e'));
    }
}
