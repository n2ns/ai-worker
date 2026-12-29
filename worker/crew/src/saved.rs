//! What the worker within Mr Six has done of a task so far, in a file for each open task, so that it can go
//! on after a restart.

use nexus_core::{Error, Message, Role, ToolCall};
use serde_json::{Value, json};
use std::{
    fs, io,
    path::{Path, PathBuf},
};

/// What stays of a picture.
pub const GONE: &str = "（图片已经拿掉了，还要看就再取一次）";

/// One task until the program ended.
#[derive(Debug, PartialEq)]
pub struct Saved {
    /// As it was in the beginning.
    pub task: String,
    /// How the hooks and the servers know it.
    pub session: String,
    /// Whether any tool has been called.
    pub acted: bool,
    /// How many messages there were before the first answer of the model.
    pub head: usize,
    pub messages: Vec<Message>,
}

/// The file of the task with this number.
pub fn file(folder: &Path, number: u64) -> PathBuf {
    folder.join(format!("{number}.json"))
}

/// Delete all but those of these tasks, which can still go on.
pub fn keep(folder: &Path, numbers: &[u64]) {
    let entries = match fs::read_dir(folder) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return,
        Err(error) => return log::warn!("cannot look for the progress of old tasks: {error}"),
    };
    // By the number alone: one that is being written has another ending.
    let old = |path: &PathBuf| {
        let stem = path.file_stem().and_then(|stem| stem.to_str());
        let number = stem.and_then(|stem| stem.parse::<u64>().ok());
        number.is_some_and(|number| !numbers.contains(&number))
    };
    let paths = entries.flatten().map(|entry| entry.path());
    paths.filter(old).for_each(|path| remove(&path));
}

pub fn remove(file: &Path) {
    if let Err(error) = fs::remove_file(file)
        && error.kind() != io::ErrorKind::NotFound
    {
        log::warn!("cannot delete the progress of a task: {error}");
    }
}

impl Saved {
    /// What there is of a task that goes on. A new task has a different text, even if it should have the
    /// same number.
    pub fn load(file: &Path, task: &str) -> Option<Self> {
        let text = match fs::read_to_string(file) {
            Ok(text) => text,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return None,
            Err(error) => {
                log::warn!("cannot read the progress of a task: {error}");
                return None;
            }
        };
        let saved = serde_json::from_str(&text).ok().and_then(|all| parse(&all));
        let Some(saved) = saved else {
            log::warn!("the file with the progress of a task is broken");
            return None;
        };
        let same = task != saved.task && task.starts_with(&saved.task);
        same.then_some(saved)
    }

    pub fn write(&self, file: &Path) -> Result<(), Error> {
        let messages = self.messages.iter().map(|message| {
            let tool = message.tool.as_ref();
            // Pictures would be far too much to write at every step.
            let content = match message.images.len() {
                0 => message.content.clone(),
                _ => format!("{}\n{GONE}", message.content),
            };
            json!({
                "role": message.role,
                "content": content,
                "joined": message.joined,
                "tool": tool.map(|call| json!([call.id, call.name, call.arguments])),
            })
        });
        let all = json!({
            "task": self.task,
            "session": self.session,
            "acted": self.acted,
            "head": self.head,
            "messages": messages.collect::<Vec<_>>(),
        });
        fs::create_dir_all(file.parent().ok_or("no folder")?)?;
        let new = file.with_extension("new");
        // It must never be readable for others, also not for a moment.
        let mut options = fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        io::Write::write_all(&mut options.open(&new)?, all.to_string().as_bytes())?;
        Ok(fs::rename(new, file)?)
    }
}

fn parse(all: &Value) -> Option<Saved> {
    let messages = all["messages"].as_array()?.iter().map(|message| {
        let tool = match &message["tool"] {
            Value::Null => None,
            tool => Some(ToolCall {
                id: tool[0].as_str()?.into(),
                name: tool[1].as_str()?.into(),
                arguments: tool[2].clone(),
            }),
        };
        Some(Message {
            role: serde_json::from_value(message["role"].clone()).ok()?,
            content: message["content"].as_str()?.into(),
            joined: message["joined"] == true,
            tool,
            images: Vec::new(),
        })
    });
    let messages: Vec<_> = messages.collect::<Option<_>>()?;
    let head = usize::try_from(all["head"].as_u64()?).ok()?;
    let whole = messages.first()?.role == Role::System && (1..=messages.len()).contains(&head);
    whole.then_some(Saved {
        task: all["task"].as_str()?.into(),
        session: all["session"].as_str()?.into(),
        acted: all["acted"].as_bool()?,
        head,
        messages,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_task_finds_only_its_own_progress_and_old_ones_are_deleted() {
        let folder = std::env::temp_dir().join(format!("nexus-saved-{}", std::process::id()));
        let message = |role, tool| Message {
            role,
            content: "字".into(),
            tool,
            images: Vec::new(),
            joined: false,
        };
        let call = ToolCall {
            id: "1".into(),
            name: "read".into(),
            arguments: json!({"a": [1]}),
        };
        let saved = Saved {
            task: "task".into(),
            session: "one".into(),
            acted: true,
            head: 1,
            messages: vec![
                message(Role::System, None),
                message(Role::Assistant, Some(call)),
            ],
        };
        let place = file(&folder, 7);
        assert_eq!(Saved::load(&place, "task again"), None);
        saved.write(&place).unwrap();
        saved.write(&file(&folder, 8)).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&place).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        assert_eq!(Saved::load(&place, "task again"), Some(saved));
        // Not the same task, although it has the number.
        assert_eq!(Saved::load(&place, "task"), None);
        assert_eq!(Saved::load(&place, "another one"), None);
        let half = place.with_extension("new");
        fs::write(&half, "").unwrap();
        keep(&folder, &[7]);
        assert!(half.exists() && place.exists() && !file(&folder, 8).exists());
        fs::write(&place, "{}").unwrap();
        assert_eq!(Saved::load(&place, "task again"), None);
        fs::remove_dir_all(folder).unwrap();
    }
}
