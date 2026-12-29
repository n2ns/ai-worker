//! What the program that loads the modules has to bring. All of it is called from several threads.

use crate::{Change, Error};
use serde_json::Value;
use std::path::PathBuf;

/// Gets every change in order. Returns false when it wants no more. It never blocks and never calls
/// [`Data`], so it can be called where the changes come in.
pub type Tell = Box<dyn FnMut(Change) -> bool + Send>;

/// The data of modules in the Host. `module` is a name that the Host takes.
pub trait Data: Send + Sync {
    fn get(&self, module: &str, key: &str) -> Result<Option<Value>, Error>;
    /// This fails if the Host is not there, and is not made up for later.
    fn put(&self, module: &str, key: &str, value: Value) -> Result<(), Error>;
    /// It is no error if there is nothing.
    fn delete(&self, module: &str, key: &str) -> Result<(), Error>;
    /// Everything whose key begins with `prefix`, in the order of the keys.
    fn list(&self, module: &str, prefix: &str) -> Result<Vec<(String, Value)>, Error>;
    /// Tell everything there is, then every change, also those from here, and everything again after each
    /// new connection. Without a connection this begins with the next one.
    fn watch(&self, module: &str, prefix: &str, tell: Tell);
}

pub trait Services: Send + Sync {
    /// Create a task and return its ID.
    fn assign(&self, to: Option<&str>, title: &str, brief: &str) -> Result<String, Error>;
    /// Ask the chat model that the user has set. What the user asks goes first. Fail if the model cannot be
    /// reached, or must not be now because the user has sent him to sleep.
    fn ask(&self, instructions: &str, text: &str) -> Result<String, Error>;
    /// Where the modules keep what is only for this computer, each in a directory of its own. It is always
    /// the same, and no other program has it. None if there is no such place: then a module that needs one
    /// cannot start.
    fn directory(&self) -> Option<PathBuf> {
        None
    }
}

/// How the client speaks for the modules. Both return at once.
pub trait Voice: Send + Sync {
    /// Say this when the time is right, and then call [`crate::Modules::spoken`] with the ID.
    fn say(&self, id: &str, module: &str, text: &str);
    /// Do not say it any more: another client has, or the module has taken it back. It may have been said
    /// already.
    fn hush(&self, id: &str);
}
