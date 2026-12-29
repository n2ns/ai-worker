//! What the modules get from this program, and which of them are closed.

use crate::{file, work::Work};
use nexus_link::{LinkError, Session};
use nexus_module::{Error, Task, program::Services};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    path::Path,
    sync::{Arc, Mutex, Weak},
};

/// The names of the closed modules, a JSON array in this file. Without the file all are open.
pub fn closed(root: &Path) -> Result<Vec<String>, String> {
    let closed = file::load(&root.join("closed-modules.json"))?;
    Ok(closed.unwrap_or_default())
}

/// What a module is told of a task of the Host.
pub fn told(task: &Value) -> Task {
    let text = |value: &Value| value.as_str().unwrap_or_default().to_owned();
    Task {
        id: text(&task["id"]),
        title: text(&task["metadata"]["title"]),
        status: text(&task["status"]),
        report: text(&task["dispatch"]["report"]),
    }
}

pub struct FromHost {
    /// Weak, because the program has to end the session while modules may still have this.
    session: Weak<Session>,
    work: Arc<dyn Work>,
    /// The open tasks that modules have handed out since the start, with their last known status.
    handed_out: Mutex<HashMap<String, String>>,
}

impl FromHost {
    pub fn new(session: &Arc<Session>, work: Arc<dyn Work>) -> Self {
        Self {
            session: Arc::downgrade(session),
            work,
            handed_out: Mutex::default(),
        }
    }

    /// The tasks handed out by modules that have changed since the last look.
    pub fn changed(&self) -> Result<Vec<Task>, LinkError> {
        let session = self.session.upgrade().ok_or(LinkError::Ended)?;
        // Not locked while the Host is asked, so that no module waits for it.
        let known = self.handed_out.lock().unwrap().clone();
        let mut changed = Vec::new();
        for (id, status) in known {
            let task = match session.call("get_task", json!({"taskId": id})) {
                Ok(task) => told(&task),
                Err(LinkError::Refused { status: 400, .. }) => {
                    self.handed_out.lock().unwrap().remove(&id);
                    continue;
                }
                Err(error) => return Err(error),
            };
            let mut handed_out = self.handed_out.lock().unwrap();
            if matches!(&*task.status, "pending" | "running") {
                handed_out.insert(id, task.status.clone());
            } else {
                handed_out.remove(&id);
            }
            if task.status != status {
                changed.push(task);
            }
        }
        Ok(changed)
    }
}

impl Services for FromHost {
    fn assign(&self, to: Option<&str>, title: &str, brief: &str) -> Result<String, Error> {
        let to = to.ok_or("the Host cannot pick a session for a task yet: name one")?;
        let session = self.session.upgrade().ok_or(LinkError::Ended)?;
        let args = json!({"to": to, "title": title, "brief": brief});
        let receipt = session.call("assign_task", args)?;
        let id = receipt["taskId"].as_str().unwrap_or_default().to_owned();
        let mut handed_out = self.handed_out.lock().unwrap();
        handed_out.insert(id.clone(), "pending".into());
        Ok(id)
    }

    fn ask(&self, instructions: &str, text: &str) -> Result<String, Error> {
        Ok(self.work.ask(instructions, text)?)
    }
}
