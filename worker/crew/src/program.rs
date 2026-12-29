//! Claude Code, as it is found on this computer.

use crate::local::{self, run};
use nexus_core::Error;
use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    thread,
    time::Duration,
};

/// How often to look again. The user may install it or sign in at any time.
const AGAIN: Duration = Duration::from_secs(60);

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Program {
    /// Before the first look has ended.
    #[default]
    Unknown,
    Missing,
    Found {
        version: String,
        /// None if it does not tell.
        signed_in: Option<bool>,
    },
}

impl Program {
    /// Whether it can get a task.
    pub fn can_work(&self) -> bool {
        matches!(self, Self::Found { signed_in, .. } if *signed_in != Some(false))
    }
}

/// Where it is, if it is there.
pub(crate) fn claude() -> Option<PathBuf> {
    // The second one is where npm on Windows keeps it.
    local::find("claude", "@anthropic-ai/claude-code/bin")
}

/// Look for it. This starts it, but it does nothing. Also tells which of its answers are missing. If it is
/// still there but `--version` times out or fails, what was known before stays.
fn find(
    before: &Program,
    program: Option<&Path>,
    run: impl Fn(&Path, &[&str]) -> Result<(bool, String), Error>,
) -> (Program, Vec<String>) {
    let Some(program) = program else {
        return (Program::Missing, Vec::new());
    };
    let mut problems = Vec::new();
    let mut ask = |arguments: &[&str]| {
        run(program, arguments)
            .inspect_err(|error| {
                problems.push(format!("Claude Code {}: {error}", arguments.join(" ")));
            })
            .ok()
    };
    let Some((_, text)) = ask(&["--version"]) else {
        let before = match before {
            Program::Unknown => Program::Missing,
            before => before.clone(),
        };
        return (before, problems);
    };
    // As in `2.1.0 (Claude Code)`.
    let version = text
        .split_whitespace()
        .find(|word| word.starts_with(|first: char| first.is_ascii_digit()))
        .unwrap_or_default();
    // This succeeds only if the user has signed in.
    let signed_in = ask(&["auth", "status"]).map(|(success, _)| success);
    let signed_in = signed_in.or(match before {
        Program::Found { signed_in, .. } => *signed_in,
        _ => None,
    });
    let found = Program::Found {
        version: version.into(),
        signed_in,
    };
    (found, problems)
}

/// Claude Code on this computer, as last seen.
#[derive(Clone, Default)]
pub struct Look(Arc<Mutex<Program>>);

impl Look {
    /// Keep looking until the end of Mr Six.
    pub fn follow(&self) {
        let seen = self.0.clone();
        thread::spawn(move || {
            let mut known = Vec::new();
            loop {
                let last = seen.lock().unwrap().clone();
                let (program, problems) = find(&last, claude().as_deref(), run);
                // This looks every minute, so say each once.
                if problems != known {
                    problems.iter().for_each(|text| log::warn!("{text}"));
                    known = problems;
                }
                if last != program {
                    log::info!("Claude Code here: {program:?}");
                    *seen.lock().unwrap() = program;
                }
                thread::sleep(AGAIN);
            }
        });
    }

    pub fn now(&self) -> Program {
        self.0.lock().unwrap().clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stays_as_it_was_when_the_version_check_times_out() {
        let before = Program::Found {
            version: "2.1.0".into(),
            signed_in: Some(true),
        };
        let timeout = |_: &Path, _: &[&str]| Err("it does not end within 5 s".into());
        let (program, problems) = find(&before, Some(Path::new("claude")), timeout);
        assert_eq!(program, before);
        assert!(program.can_work());
        assert!(!problems.is_empty());

        // If the program itself is gone, so is what was known.
        assert_eq!(find(&before, None, timeout).0, Program::Missing);
    }
}
