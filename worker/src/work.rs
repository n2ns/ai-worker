//! Who does the tasks and answers the modules: what [`crate::run`] gets.

use nexus_core::{Cancel, Contact};

pub trait Work: Send + Sync {
    /// Do what the brief asks and return the result, or why it failed. This runs in a thread of its own,
    /// one task at a time. A task that goes on `again` was interrupted before by the end of the program.
    /// Once it is cancelled nobody wants the result, so it should end soon.
    fn run(
        &self,
        brief: &str,
        again: bool,
        cancel: &Cancel,
        contact: &mut dyn Contact,
    ) -> Result<String, String>;

    /// The answer of the chat model for a module, or why there is none.
    fn ask(&self, instructions: &str, text: &str) -> Result<String, String>;

    /// The program ends. Nothing that was started for a task may run on after this.
    fn end(&self) {}
}
