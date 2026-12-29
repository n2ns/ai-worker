//! Skills: folders with a `SKILL.md` that tells how to do a certain kind of work. A model sees only
//! their names and what they are for, and reads one when it needs it.

mod file;
mod header;

use header::Header;
use nexus_core::{Cancel, Error, Output, Tool, Toolbox};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    io::ErrorKind,
    panic::{AssertUnwindSafe, catch_unwind},
    path::{Path, PathBuf},
    sync::{
        Arc, Condvar, Mutex, MutexGuard,
        mpsc::{Sender, channel},
    },
    thread,
    time::{Duration, Instant},
};

const TOOL: &str = "read_skill";
/// The file that makes a folder a skill.
const MAIN: &str = "SKILL.md";
/// Do not look at the disk again within this time.
const FRESH: Duration = Duration::from_secs(1);
/// How long to wait for a slow disk before using what was there the last time.
const PATIENCE: Duration = Duration::from_millis(50);

/// A skill for the window.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Skill {
    pub name: String,
    pub description: String,
    pub enabled: bool,
}

/// Clones share the choice of the user.
#[derive(Clone, Default)]
pub struct Skills(Arc<Shared>);

#[derive(Default)]
struct Shared {
    folders: Vec<PathBuf>,
    state: Mutex<State>,
    looked: Condvar,
}

#[derive(Default)]
struct State {
    found: Found,
    off: BTreeSet<String>,
    /// The thread is looking at the disk.
    looking: bool,
    /// Asks the thread to look. It ends when this is gone.
    looker: Option<Sender<()>>,
    last: Option<Instant>,
}

#[derive(Default)]
struct Found {
    /// By their names.
    skills: BTreeMap<String, Entry>,
    /// Why some cannot be used. This keeps the log from repeating it.
    broken: BTreeMap<PathBuf, String>,
}

struct Entry {
    description: String,
    folder: PathBuf,
    not_for_models: bool,
}

impl Skills {
    /// Look for skills in these folders. Of two with the same name, the one in the earlier folder
    /// counts.
    pub fn new(folders: Vec<PathBuf>) -> Self {
        let skills = Self(Arc::new(Shared {
            folders,
            ..Shared::default()
        }));
        skills.look(&mut skills.0.state.lock().unwrap());
        skills
    }

    /// All but these can be used from now on.
    pub fn turn_off(&self, names: BTreeSet<String>) {
        self.0.state.lock().unwrap().off = names;
    }

    /// All that a model may use, by their names.
    pub fn all(&self) -> Vec<Skill> {
        Self::list(&self.current())
    }

    /// The same for a window, which must not wait. What is new on the disk comes with a later call.
    pub fn known(&self) -> Vec<Skill> {
        Self::list(&self.look_again())
    }

    fn list(state: &State) -> Vec<Skill> {
        let skill = |(name, entry): (&String, &Entry)| Skill {
            name: name.clone(),
            description: entry.description.clone(),
            enabled: !state.off.contains(name),
        };
        state.found.skills.iter().map(skill).collect()
    }

    /// What is there now, or was a moment ago if the disk is slow.
    fn current(&self) -> MutexGuard<'_, State> {
        let wait = self
            .0
            .looked
            .wait_timeout_while(self.look_again(), PATIENCE, |state| state.looking);
        wait.unwrap().0
    }

    /// Begin to look at the disk if the last time was too long ago.
    fn look_again(&self) -> MutexGuard<'_, State> {
        let mut state = self.0.state.lock().unwrap();
        if state.last.is_none_or(|last| last.elapsed() >= FRESH) {
            self.look(&mut state);
        }
        state
    }

    /// Look at the disk in a thread of its own, so that nobody waits for it. It is always the same
    /// thread: the settings ask every second, and once a window is drawn with OpenGL, the driver of
    /// NVIDIA for Windows loses about 60 KB with each thread that ends.
    fn look(&self, state: &mut State) {
        if state.looking {
            return;
        }
        let looker = state.looker.as_ref();
        if looker.is_some_and(|looker| looker.send(()).is_ok()) {
            state.looking = true;
            return;
        }
        let (looker, asked) = channel();
        // Otherwise the thread would keep this forever.
        let shared = Arc::downgrade(&self.0);
        let look = move || {
            while asked.recv().is_ok() {
                let Some(shared) = shared.upgrade() else {
                    return;
                };
                shared.look();
            }
        };
        match thread::Builder::new().name("skills".into()).spawn(look) {
            Ok(_) => {
                state.looking = looker.send(()).is_ok();
                state.looker = Some(looker);
            }
            Err(error) => {
                let count = state.found.skills.len();
                log::warn!("cannot look for skills, go on with the {count} from before: {error}");
            }
        }
    }
}

impl Shared {
    fn look(&self) {
        let found = catch_unwind(AssertUnwindSafe(|| find(&self.folders)));
        let mut state = self.state.lock().unwrap();
        match found {
            Ok(found) => {
                for (path, reason) in &found.broken {
                    if state.found.broken.get(path) != Some(reason) {
                        log::warn!("no skill from {}: {reason}", path.display());
                    }
                }
                state.found = found;
            }
            Err(_) => {
                let count = state.found.skills.len();
                log::error!("looking for skills crashed, go on with the {count} from before");
            }
        }
        state.last = Some(Instant::now());
        state.looking = false;
        self.looked.notify_all();
    }
}

fn find(folders: &[PathBuf]) -> Found {
    let mut found = Found::default();
    for folder in folders {
        let entries = match folder.read_dir() {
            Ok(entries) => entries,
            // Most people have no skills.
            Err(error) if error.kind() == ErrorKind::NotFound => continue,
            Err(error) => {
                found.broken.insert(folder.clone(), error.to_string());
                continue;
            }
        };
        let mut paths: Vec<_> = entries.flatten().map(|entry| entry.path()).collect();
        // The order of the disk is not always the same.
        paths.sort();
        for path in paths {
            // This follows links.
            if !path.join(MAIN).exists() {
                continue;
            }
            match introduce(&path) {
                Ok(header) => {
                    let name = name(&path, &header);
                    let entry = Entry {
                        description: header.description,
                        folder: path,
                        not_for_models: header.not_for_models,
                    };
                    found.skills.entry(name).or_insert(entry);
                }
                Err(reason) => {
                    found.broken.insert(path, reason);
                }
            }
        }
    }
    // Only now, so that none takes the place of one with the same name in an earlier folder.
    found.skills.retain(|_, entry| !entry.not_for_models);
    found
}

fn name(folder: &Path, header: &Header) -> String {
    header.name.clone().unwrap_or_else(|| {
        let name = folder.file_name().unwrap_or_default();
        name.to_string_lossy().into_owned()
    })
}

fn introduce(folder: &Path) -> Result<Header, String> {
    let text = file::read(folder, MAIN).map_err(|problem| problem.reason())?;
    header::parse(&text.content)
}

impl Toolbox for Skills {
    fn tools(&self) -> Vec<Tool> {
        let skills: Vec<_> = self
            .all()
            .into_iter()
            .filter(|skill| skill.enabled)
            .collect();
        if skills.is_empty() {
            return Vec::new();
        }
        let mut description = "读一个技能。技能写着某类活该怎么做。要做的事和下面哪个技能对得上，\
            就先读它，再照着做。现有的技能："
            .to_string();
        for Skill {
            name,
            description: about,
            ..
        } in skills
        {
            description += &format!("\n- {name}：{about}");
        }
        vec![Tool {
            name: TOOL.into(),
            description,
            parameters: json!({
                "type": "object",
                "properties": {
                    "name": { "type": "string", "description": "技能的名字" },
                    "file": {
                        "type": "string",
                        "description": "技能文件夹里的另一个文件，写相对路径，例如 docs/more.md。\
                            不填就读技能的正文",
                    },
                    "offset": {
                        "type": "integer",
                        "description": "从第几个字节开始读（默认 0），文件较长时用来继续读后面的内容",
                    },
                },
                "required": ["name"],
            }),
        }]
    }

    fn call(
        &self,
        _: &str,
        tool: &str,
        arguments: &Value,
        cancel: &Cancel,
    ) -> Result<Output, Error> {
        if tool != TOOL {
            return Err(format!("没有 {tool} 这个工具").into());
        }
        let name = arguments["name"]
            .as_str()
            .ok_or("要用 name 写明技能的名字")?;
        let file = match &arguments["file"] {
            Value::Null => MAIN,
            Value::String(file) if file.trim().is_empty() => MAIN,
            Value::String(file) => file,
            _ => return Err("file 要写成文字".into()),
        };
        let offset = match &arguments["offset"] {
            Value::Null => 0,
            Value::Number(number) => number.as_u64().ok_or("offset 要写成非负整数")?,
            _ => return Err("offset 要写成非负整数".into()),
        };
        let missing = || format!("没有叫 {name} 的技能");
        let folder = {
            let state = self.current();
            let entry = state.found.skills.get(name);
            let off = state.off.contains(name);
            let Some(entry) = entry.filter(|_| !off) else {
                // The model may have made up the name.
                let count = state.found.skills.len();
                log::warn!("no skill for the model, turned off: {off}, there are {count}");
                return Err(missing().into());
            };
            entry.folder.clone()
        };
        if cancel.cancelled() {
            return Err("已取消".into());
        }
        // The skill may have changed since the last look, so what counts is what it says now.
        let broken = |reason: &str| log::warn!("cannot read the skill {name}: {reason}");
        let main = file::read(&folder, MAIN).inspect_err(|problem| broken(&problem.reason()))?;
        let header = header::parse(&main.content).inspect_err(|reason| broken(reason))?;
        if header.not_for_models || self::name(&folder, &header) != name {
            broken("it has another name now or is not for models");
            return Err(missing().into());
        }
        let text = if file == MAIN && offset == 0 {
            main
        } else {
            file::read_from(&folder, file, offset)
                .inspect_err(|problem| broken(&format!("another file, {}", problem.reason())))?
        };
        log::info!("read {} bytes of the skill {name}", text.content.len());
        let mut result = String::new();
        if file == MAIN && offset == 0 {
            // The model needs this to run the scripts of the skill.
            let folder = std::path::absolute(&folder)?;
            result += &format!("技能文件夹：{}\n\n", folder.display());
        }
        result += &text.content;
        if text.left_out > 0 {
            result += &format!(
                "\n\n（文件太长，后面还有 {} 字节没有给出，可用 offset={} 继续读）",
                text.left_out, text.next_offset
            );
        }
        Ok(result.into())
    }
}

#[cfg(test)]
mod tests;
