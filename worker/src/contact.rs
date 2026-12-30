//! How the present task reaches the session that has assigned it, through the main thread.

use crate::{Happened, letters::Added};
use nexus_core::{Contact, Standing};
use nexus_language::tr;
use std::sync::mpsc::Sender;

pub struct Line {
    /// The same after a restart.
    pub number: u64,
    pub added: Added,
    pub happened: Sender<Happened>,
    /// The last progress, which is the question while it asks something.
    pub last: String,
    pub asks: bool,
    pub steps: u64,
    /// More about the result than what it says aloud.
    pub details: String,
}

impl Contact for Line {
    // This text can include tool inputs and model output. Only a question is sent verbatim.
    fn progress(&mut self, text: String) {
        self.last = text;
    }

    fn tool_step(&mut self, name: &str) {
        if self.asks {
            return;
        }
        self.steps += 1;
        let step = self.steps;
        // Only fixed descriptions leave the worker, never model-generated names or arguments.
        let report = match name {
            "Bash" | "PowerShell" => tr!(
                "第 {step} 步，正在执行命令",
                "Step {step}, running a command"
            ),
            "Read" => tr!("第 {step} 步，正在读取文件", "Step {step}, reading a file"),
            "Edit" | "Write" => tr!("第 {step} 步，正在更新文件", "Step {step}, updating a file"),
            "Glob" | "Grep" => tr!("第 {step} 步，正在搜索文件", "Step {step}, searching files"),
            _ => tr!("第 {step} 步，正在调用工具", "Step {step}, using a tool"),
        };
        let _ = self.happened.send(Happened::Progress(report));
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc::channel;

    #[test]
    fn private_details_and_silence_do_not_advance_the_task() {
        let (happened, events) = channel();
        let mut line = Line {
            number: 1,
            added: Added::default(),
            happened,
            last: String::new(),
            asks: false,
            steps: 0,
            details: String::new(),
        };
        line.progress("An internal command".into());
        line.still("Silence".into());
        line.tool_step("unknown model-supplied name");
        assert!(matches!(events.try_recv(), Ok(Happened::Progress(step))
            if step == tr!("第 1 步，正在调用工具", "Step 1, using a tool")));
        line.progress("Which file?".into());
        line.stands(Standing::Asking);
        line.tool_step("Read");
        line.still("Silence".into());
        assert!(
            matches!(events.try_recv(), Ok(Happened::Asks(Some(question)))
            if question == "Which file?")
        );
        assert!(events.try_recv().is_err());
    }
}
