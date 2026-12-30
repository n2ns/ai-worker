//! The messages that were handled, in a small file: the Host delivers one again when the link
//! ended before it was confirmed.

use crate::LinkError;
use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    fs::{self, File},
    io::{ErrorKind, Write},
    path::PathBuf,
};

const KEPT: usize = 1000;

pub(crate) struct Handled {
    path: PathBuf,
    keys: VecDeque<String>,
}

impl Handled {
    pub fn open(path: PathBuf) -> Result<Self, LinkError> {
        let failed = |why: String| LinkError::Local(format!("{}: {why}", path.display()));
        let keys = match fs::read(&path) {
            Ok(raw) => serde_json::from_slice::<Value>(&raw)
                .ok()
                .and_then(|state| {
                    let keys = state["handled"].as_array()?;
                    // The name of the client in the ids of the sessions was another one.
                    let key = |k: &Value| Some(k.as_str()?.replacen("mr-six:", "sixer:", 1));
                    keys.iter().map(key).collect()
                })
                .ok_or_else(|| failed("not a state file of the link".into()))?,
            Err(e) if e.kind() == ErrorKind::NotFound => VecDeque::new(),
            Err(e) => return Err(failed(e.to_string())),
        };
        let handled = Self { path, keys };
        // A place that cannot be written shows now and not with the first message.
        handled.save(&handled.keys)?;
        Ok(handled)
    }

    pub fn has(&self, key: &str) -> bool {
        self.keys.iter().any(|k| k == key)
    }

    /// On disk when this returns.
    pub fn add(&mut self, new: &[String]) -> Result<(), LinkError> {
        let mut keys = self.keys.clone();
        keys.extend(new.iter().filter(|k| !self.has(k)).cloned());
        keys.drain(..keys.len().saturating_sub(KEPT));
        self.save(&keys)?;
        self.keys = keys;
        Ok(())
    }

    fn save(&self, keys: &VecDeque<String>) -> Result<(), LinkError> {
        let mut new = self.path.clone().into_os_string();
        new.push(".new");
        File::create(&new)
            .and_then(|mut file| {
                file.write_all(json!({"handled": keys}).to_string().as_bytes())?;
                file.sync_all()
            })
            .and_then(|()| fs::rename(&new, &self.path))
            .map_err(|e| LinkError::Local(format!("{}: {e}", self.path.display())))
    }
}
