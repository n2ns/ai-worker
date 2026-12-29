//! The rules of the user, from their file to the models.

use nexus_core::own_rules::OwnRules;
use nexus_settings::{RulesFile, rules_in_use};
use std::sync::Mutex;

/// The file for the models, which read it for every task.
pub struct Current {
    file: RulesFile,
    /// The last problem in the log, so that it is there only once.
    told: Mutex<Option<String>>,
}

impl Current {
    pub fn new(file: RulesFile) -> Self {
        Self {
            file,
            told: Mutex::default(),
        }
    }
}

impl OwnRules for Current {
    fn text(&self) -> String {
        let (text, problem) = match self.file.read() {
            Ok(text) => (rules_in_use(&text).to_owned(), None),
            Err(error) => (String::new(), Some(error.to_string())),
        };
        let mut told = self.told.lock().unwrap();
        if *told != problem {
            if let Some(problem) = &problem {
                let path = self.file.path().display();
                log::warn!(
                    "cannot read the rules of the user in {path}, so they do not count: {problem}"
                );
            }
            *told = problem;
        }
        text
    }
}
