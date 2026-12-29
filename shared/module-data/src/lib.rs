//! Keeps the data of modules in the Host: what `nexus-module` asks of a program, done with `nexus-link`.
//! The worker and the client both load their modules with it.

use nexus_link::{Link, WatchEvent};
use nexus_module::{
    Change, Error,
    program::{Data, Tell},
};
use serde_json::Value;
use std::{sync::Arc, thread};

pub struct HostData(pub Arc<Link>);

impl Data for HostData {
    fn get(&self, module: &str, key: &str) -> Result<Option<Value>, Error> {
        Ok(self.0.get(module, key)?)
    }

    fn put(&self, module: &str, key: &str, value: Value) -> Result<(), Error> {
        Ok(self.0.put(module, key, value)?)
    }

    fn delete(&self, module: &str, key: &str) -> Result<(), Error> {
        Ok(self.0.delete(module, key)?)
    }

    fn list(&self, module: &str, prefix: &str) -> Result<Vec<(String, Value)>, Error> {
        Ok(self.0.list(module, prefix)?)
    }

    fn watch(&self, module: &str, prefix: &str, mut tell: Tell) {
        let events = self.0.watch(module, prefix);
        let name = format!("watch {module}");
        // It ends with the link, or with the first change that nobody wants.
        let forward = move || {
            for event in events {
                let change = match event {
                    WatchEvent::All(items) => Change::All(items),
                    WatchEvent::Put { key, value } => Change::Put { key, value },
                    WatchEvent::Deleted { key } => Change::Deleted { key },
                    WatchEvent::Refused(why) => {
                        log::error!("{name}: {why}");
                        continue;
                    }
                };
                if !tell(change) {
                    return;
                }
            }
        };
        if let Err(error) = thread::Builder::new().spawn(forward) {
            log::error!("cannot watch the data of {module}: {error}");
        }
    }
}
