//! Those who carry out the tasks of the user: the worker within Mr Six, and Claude Code
//! if it is on this computer.

mod builtin;
mod channel;
mod claude_code;
mod claude_helper;
mod crew;
mod hands;
mod helper;
mod hooks;
mod local;
mod permissions;
mod program;
mod projects;
pub mod saved;
mod shell;

pub use builtin::Builtin;
pub use claude_helper::{CLAUDE_CODE, ClaudeHelper};
pub use crew::{Crew, builtin_name};
pub use hands::Hands;
pub use local::all_ended;
pub use program::{Look, Program};
