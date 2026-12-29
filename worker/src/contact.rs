//! How the present task reaches the session that has assigned it, through the main thread.

use crate::{Happened, letters::Added};
use nexus_core::{Contact, Standing};
use std::sync::mpsc::Sender;

pub struct Line {
    /// The same after a restart.
    pub number: u64,
    pub added: Added,
    pub happened: Sender<Happened>,
    /// The last progress, which is the question while it asks something.
    pub last: String,
    pub asks: bool,
    /// More about the result than what it says aloud.
    pub details: String,
}

impl Contact for Line {
    /// The Host has no place for it yet.
    fn progress(&mut self, text: String) {
        self.last = text;
    }

    fn still(&mut self, _: String) {}

    fn stands(&mut self, standing: Standing) {
        let asks = standing == Standing::Asking;
        if asks != self.asks {
            self.asks = asks;
            let question = asks.then(|| self.last.clone());
            let _ = self.happened.send(Happened::Asks(question));
        }
    }

    fn details(&mut self, text: String) {
        self.details = text;
    }

    fn added(&mut self) -> Option<String> {
        let letters = std::mem::take(&mut *self.added.lock().unwrap());
        if letters.is_empty() {
            return None;
        }
        let _ = self.happened.send(Happened::Heard);
        let texts: Vec<_> = letters.into_iter().map(|letter| letter.text).collect();
        Some(texts.join("\n"))
    }

    fn answers(&self) -> bool {
        true
    }

    fn number(&self) -> u64 {
        self.number
    }
}
