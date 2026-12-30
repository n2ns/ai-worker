//! User settings and their storage, including the cloud model and how long Sixer waits.
//! The system keeps the API keys.

mod keys;
mod login;
mod manner;
mod mcp_file;
mod own_rules;
mod sign_ins;
mod tool_server;
pub use login::{Login, Logins};
pub use manner::{Manner, Quiet, Style};
pub use mcp_file::parse_mcp_servers;
pub use nexus_services::{Switch, Thinking};
pub use own_rules::{RULES_LIMIT, RulesFile, rules_in_use};
pub use sign_ins::SignIns;
pub use tool_server::ToolServer;

use keys::Keys;
use mcp_file::{McpDoc, McpLayout};
use nexus_language::{Language, tr};
use nexus_services::{Preset, Service, Setup};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::{self, ErrorKind},
    path::{Path, PathBuf},
    time::Duration,
};
use url::Url;

pub type Error = Box<dyn std::error::Error + Send + Sync>;

/// A service with the chat completions API of OpenAI, which most of them offer.
#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize)]
#[serde(default)]
pub struct Provider {
    pub name: String,
    pub base_url: String,
    pub model: String,
    pub api_key: String,
    /// More fields for each request, which the user has written into the file. What a service needs by
    /// itself comes from [`Provider::request_extra`] and only goes to its own address.
    pub extra: Value,
    /// None follows the existing file's explicit effort or the low-latency default.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thinking: Option<bool>,
    /// The plan of the ChatGPT account that is signed in pays for it, and never the key.
    pub plan: bool,
    /// Since when that account can be used, as far as the settings know. Another time is another
    /// session, so that nobody goes on leaving out a provider because of the last one.
    #[serde(skip)]
    pub signed_in: Option<u64>,
}

/// The UI and the routing lists accept the same service addresses.
pub fn is_address(url: &str) -> bool {
    let rest = ["http://", "https://"]
        .iter()
        .find_map(|scheme| url.strip_prefix(scheme));
    rest.is_some_and(|rest| !rest.starts_with('/') && !rest.contains(' '))
        && Url::parse(url).is_ok_and(|url| url.has_host())
}

impl Provider {
    /// What is special about the service at its address.
    pub fn service(&self) -> &'static dyn Service {
        let service = nexus_services::of(&self.base_url);
        let with_plan = self.plan.then(|| service.with_plan()).flatten();
        with_plan.unwrap_or(service)
    }

    /// Whether the plan of an account can pay at its address.
    pub fn offers_plan(&self) -> bool {
        nexus_services::of(&self.base_url).with_plan().is_some()
    }

    pub fn setup(&self) -> Setup<'_> {
        Setup {
            model: &self.model,
            extra: &self.extra,
            thinking: self.thinking,
        }
    }

    /// Whether its model thinks before it answers, and whether the user can choose that.
    pub fn thinks(&self) -> Thinking {
        self.service().thinking(&self.setup())
    }

    /// The fields to add to a request. The original ones stay, so that the user can switch models and
    /// back.
    pub fn request_extra(&self) -> Value {
        self.service().fields(&self.setup())
    }

    /// Whether it can answer. A service on this computer needs no key.
    pub fn is_ready(&self) -> bool {
        !self.model.trim().is_empty() && self.has_access()
    }

    /// Task models share the connection but can supply their own model name.
    pub fn has_access(&self) -> bool {
        if self.plan {
            // A key that is there too must not pay instead.
            return self.offers_plan() && self.signed_in.is_some();
        }
        let local = Url::parse(&self.base_url).is_ok_and(|url| {
            url.scheme() == "http" && matches!(url.host_str(), Some("localhost" | "127.0.0.1"))
        });
        is_address(&self.base_url) && (!self.api_key.is_empty() || local)
    }
}

/// Independent task preferences contain no provider addresses or credentials.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(default)]
pub struct TaskModels {
    pub follow: bool,
    pub order: Vec<String>,
    pub enabled: BTreeSet<String>,
    /// Those that are missing here use the model of the chat.
    pub models: BTreeMap<String, String>,
}

impl Default for TaskModels {
    fn default() -> Self {
        Self {
            follow: true,
            order: Vec::new(),
            enabled: BTreeSet::new(),
            models: BTreeMap::new(),
        }
    }
}

/// The models that the user recommends for all programs, each as the name of its provider in the settings
/// and what that calls it. They count until the user chooses something here.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Recommended {
    pub chat: Option<(String, String)>,
    pub tasks: Option<(String, String)>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Appearance {
    Light,
    Dark,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Character {
    Badger,
    Bear,
    #[default]
    #[serde(other)]
    Sprout,
}

/// See [`Config::task_delay`].
const LONGEST_DELAY: u32 = 10;

pub const WORKER_ID: &str = "sixer:worker";

/// The old worker required a built-in entry and used Claude Code only ahead of it.
fn legacy_claude(choices: &[HelperChoice]) -> bool {
    let Some(builtin) = choices.iter().position(|it| it.id == "builtin") else {
        return false;
    };
    choices[..builtin]
        .iter()
        .any(|it| it.id == "claude-code" && it.on)
}

/// What the user wants of one who can do tasks.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default)]
pub struct HelperChoice {
    pub id: String,
    /// The last name of a session, to show it also while it is gone.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub name: String,
    /// It gets tasks that do not name it.
    pub on: bool,
}

/// The hub through which other devices of the user send tasks to this computer.
#[derive(Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default)]
pub struct Hub {
    /// Take tasks from there. The user turns this on after the pairing.
    pub on: bool,
    /// Empty while this computer is not paired.
    pub url: String,
    /// How the hub calls this computer.
    pub name: String,
    /// Whoever has it can act as this computer.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub token: String,
}

impl std::fmt::Debug for Hub {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Hub")
            .field("on", &self.on)
            .field("url", &self.url)
            .field("name", &self.name)
            .field("token", &"[REDACTED]")
            .finish()
    }
}

impl Hub {
    /// How the settings call its token, see [`Config::unread`].
    const TOKEN: &str = "hub";

    pub fn is_paired(&self) -> bool {
        !self.url.is_empty()
    }

    /// The name under which the system keeps the token, so that no other hub gets it.
    fn entry(&self) -> String {
        format!("hub {} {}", self.url, self.name)
    }
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(default)]
pub struct Config {
    /// The names of the providers in the order to ask them. Those that are missing here come after
    /// them, see [`Config::names`].
    pub order: Vec<String>,
    pub providers: BTreeMap<String, Provider>,
    /// The names of the providers that the user does not want to use for now.
    pub providers_off: BTreeSet<String>,
    /// Go back to sleep after this many seconds without a word.
    pub patience: u32,
    /// The user knows that the program stays in the tray when the window is closed.
    pub knows_tray: bool,
    /// Without one, follow the system.
    pub language: Option<Language>,
    /// None follows the desktop independently of the scene time.
    pub theme: Option<Appearance>,
    /// The same character in the main window and on the desktop.
    pub character: Character,
    /// Keep the main window in front of other windows.
    pub always_on_top: bool,
    /// Show the companion while the main window is hidden or minimized.
    pub desktop_pet: bool,
    /// Closing the main window ends the program instead of leaving it in the tray.
    pub quit_on_close: bool,
    /// Also say that a task has failed, and not only show it.
    pub speak_failures: bool,
    /// How many seconds the user has to add to a new task before it begins.
    pub task_delay: u32,
    /// The worker uses Claude Code instead of its built-in model.
    pub worker_claude: bool,
    /// The model of Claude Code, by a name that its program knows. Empty leaves it to the program.
    pub worker_model: String,
    /// None until independent settings are used for the first time.
    pub task_models: Option<TaskModels>,
    /// The servers with tools for the built-in worker, by the names that the user gave them.
    pub tool_servers: BTreeMap<String, ToolServer>,
    /// The names of the skills that the built-in worker does not get.
    pub skills_off: BTreeSet<String>,
    /// The debug mode, see [`Config::debugs`]. None until the user decides. It has an edit of its own,
    /// so [`Config::update`] leaves it and `request_gap` as they are.
    pub log_chat: Option<bool>,
    /// The least time between two requests to one model service in the debug mode, in seconds.
    pub request_gap: u32,
    /// Remember past conversations across restarts. It has an edit of its own, so
    /// [`Config::update`] leaves it as it is.
    pub remember_chat: bool,
    /// What the user calls him. None for the usual name. It has an edit of its own, so
    /// [`Config::update`] leaves it as it is.
    pub name: Option<String>,
    /// How much he says, and when he keeps his voice down.
    pub manner: Manner,
    /// Global shortcut to toggle the microphone (canonical form like `Ctrl+Alt+M`, empty when
    /// disabled). It has an edit of its own, so [`Config::update`] leaves it as it is.
    pub mute_hotkey: String,
    /// Whether the sessions on n2n-nexus can get tasks, and the address of its host. Both have an edit
    /// of their own, so [`Config::update`] leaves them as they are.
    pub nexus: bool,
    pub nexus_at: String,
    /// It has an edit of its own, so [`Config::update`] leaves it as it is.
    pub hub: Hub,
    /// Those who can do tasks, in the order to ask them. Empty until the user changes something. It has
    /// an edit of its own, so [`Config::update`] leaves it as it is.
    pub helpers: Vec<HelperChoice>,
    /// The keys that the system did not hand out: the name of the provider, or see
    /// [`ToolServer::each_secret`].
    #[serde(skip)]
    pub unread: BTreeSet<String>,
    /// The keys that the user has entered since the settings were read, by the same names.
    #[serde(skip)]
    pub entered: BTreeSet<String>,
    /// Why `mcp.json` could not be read, so `tool_servers` does not have what is in it. Other settings
    /// still work, and `mcp.json` is not written.
    #[serde(skip)]
    pub mcp_problem: Option<String>,
    /// Set with [`Config::recommend`].
    #[serde(skip)]
    pub recommended: Recommended,
}

impl Default for Config {
    fn default() -> Self {
        let provider = |preset: Preset| {
            let provider = Provider {
                name: preset.name.into(),
                base_url: preset.address.into(),
                model: preset.model.into(),
                extra: json!({}),
                ..Provider::default()
            };
            (preset.key.into(), provider)
        };
        Self {
            order: Vec::new(),
            providers: nexus_services::presets().map(provider).collect(),
            providers_off: BTreeSet::new(),
            patience: 12,
            knows_tray: false,
            language: None,
            theme: None,
            character: Character::default(),
            always_on_top: true,
            desktop_pet: true,
            quit_on_close: false,
            speak_failures: true,
            task_delay: 3,
            worker_claude: false,
            worker_model: String::new(),
            task_models: None,
            skills_off: BTreeSet::new(),
            tool_servers: BTreeMap::new(),
            log_chat: None,
            request_gap: 6,
            remember_chat: true,
            name: None,
            manner: Manner::default(),
            mute_hotkey: "Ctrl+Alt+M".into(),
            nexus: false,
            nexus_at: "http://127.0.0.1:5799".into(),
            hub: Hub::default(),
            helpers: Vec::new(),
            unread: BTreeSet::new(),
            entered: BTreeSet::new(),
            mcp_problem: None,
            recommended: Recommended::default(),
        }
    }
}

#[derive(Default, Deserialize, Serialize)]
struct FileProvider {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    base_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    api_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    extra: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    thinking: Option<bool>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    plan: bool,
}

impl FileProvider {
    fn is_empty(&self) -> bool {
        self.name.is_none()
            && self.base_url.is_none()
            && self.model.is_none()
            && self.api_key.is_none()
            && self.extra.is_none()
            && self.thinking.is_none()
            && !self.plan
    }

    fn apply(self, target: &mut Provider) {
        if let Some(name) = self.name {
            target.name = name;
        }
        if let Some(base_url) = self.base_url {
            target.base_url = base_url;
        }
        if let Some(model) = self.model {
            target.model = model;
        }
        if let Some(api_key) = self.api_key {
            target.api_key = api_key;
        }
        target.thinking = self.thinking;
        target.plan = self.plan;
        if let Some(extra) = self.extra {
            target.extra = extra;
        }
    }

    fn diff(current: &Provider, default: &Provider) -> Self {
        Self {
            name: (current.name != default.name).then(|| current.name.clone()),
            base_url: (current.base_url != default.base_url).then(|| current.base_url.clone()),
            model: (current.model != default.model).then(|| current.model.clone()),
            api_key: (current.api_key != default.api_key).then(|| current.api_key.clone()),
            thinking: current.thinking,
            plan: current.plan,
            extra: (current.extra != default.extra).then(|| current.extra.clone()),
        }
    }
}

#[derive(Default, Deserialize, Serialize)]
struct FileConfig {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    order: Vec<String>,
    /// From an earlier version, which asked those of `first` and then this one.
    #[serde(default, skip_serializing)]
    active: Option<String>,
    #[serde(default, skip_serializing)]
    first: Vec<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    providers: BTreeMap<String, FileProvider>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    providers_off: BTreeSet<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    patience: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    knows_tray: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    language: Option<Language>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    theme: Option<Appearance>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    character: Option<Character>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    always_on_top: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    desktop_pet: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    quit_on_close: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    speak_failures: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    task_delay: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    worker_claude: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    worker_model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    task_models: Option<TaskModels>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    skills_off: BTreeSet<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    log_chat: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    request_gap: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    remember_chat: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    manner: Option<Manner>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    mute_hotkey: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    nexus: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    nexus_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    hub: Option<Hub>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    helpers: Vec<HelperChoice>,
}

fn clamp_gap(seconds: u32) -> u32 {
    seconds.clamp(5, 60)
}

fn mcp_path(path: &Path) -> PathBuf {
    path.with_file_name("mcp.json")
}

#[cfg(unix)]
fn restrict_permissions(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    if let Ok(meta) = fs::metadata(path)
        && meta.permissions().mode() & 0o777 != 0o600
        && let Err(error) = fs::set_permissions(path, fs::Permissions::from_mode(0o600))
    {
        log::warn!("cannot set permissions on {}: {error}", path.display());
    }
}

impl FileConfig {
    fn read(path: &Path) -> Result<Self, Error> {
        let text = match fs::read_to_string(path) {
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Self::default()),
            text => text.inspect_err(|error| {
                log::error!("cannot read the settings in {}: {error}", path.display());
            })?,
        };
        Ok(
            serde_json::from_str(without_mark(&text)).inspect_err(|error| {
                // Its text can quote a key, so only tell where it is.
                log::error!(
                    "the settings in {} are broken in line {}, column {}: {:?}",
                    path.display(),
                    error.line(),
                    error.column(),
                    error.classify()
                );
            })?,
        )
    }

    fn into_config(self) -> Config {
        let mut order = self.order;
        let earlier = order.is_empty();
        if earlier {
            order = self.first;
            if let Some(active) = self.active {
                order.retain(|name| *name != active);
                order.push(active);
            }
        }
        let mut config = Config {
            order,
            ..Config::default()
        };
        if let Some(patience) = self.patience {
            config.patience = patience;
        }
        if let Some(knows_tray) = self.knows_tray {
            config.knows_tray = knows_tray;
        }
        config.theme = self.theme;
        config.character = self.character.unwrap_or_default();
        if let Some(language) = self.language {
            config.language = Some(language);
        }
        if let Some(show) = self.desktop_pet {
            config.desktop_pet = show;
        }
        if let Some(quit) = self.quit_on_close {
            config.quit_on_close = quit;
        }
        if let Some(always_on_top) = self.always_on_top {
            config.always_on_top = always_on_top;
        }
        if let Some(speak_failures) = self.speak_failures {
            config.speak_failures = speak_failures;
        }
        if let Some(task_delay) = self.task_delay {
            config.task_delay = task_delay.min(LONGEST_DELAY);
        }
        if let Some(worker_model) = self.worker_model {
            config.worker_model = worker_model;
        }
        config.task_models = self.task_models;
        config.skills_off = self.skills_off;
        config.providers_off = self.providers_off;
        config.log_chat = self.log_chat;
        if let Some(gap) = self.request_gap {
            config.request_gap = gap;
        }
        if let Some(remember_chat) = self.remember_chat {
            config.remember_chat = remember_chat;
        }
        config.name = self.name;
        if let Some(manner) = self.manner {
            config.manner = manner.tidy();
        }
        if let Some(mute_hotkey) = self.mute_hotkey {
            config.mute_hotkey = mute_hotkey;
        }
        if let Some(nexus) = self.nexus {
            config.nexus = nexus;
        }
        if let Some(nexus_at) = self.nexus_at.filter(|at| !at.trim().is_empty()) {
            config.nexus_at = nexus_at;
        }
        config.hub = self.hub.unwrap_or_default();
        config.helpers = self.helpers;
        // The name of the client in the ids of the sessions was another one.
        for it in &mut config.helpers {
            if let Some(session) = it.id.strip_prefix("mr-six:") {
                it.id = format!("sixer:{session}");
            }
        }
        config.worker_claude = self
            .worker_claude
            .unwrap_or_else(|| legacy_claude(&config.helpers));
        // Routing used the earlier slot even when Claude Code was disabled.
        let mut placed = config.helpers.iter().any(|it| it.id == WORKER_ID);
        config.helpers.retain_mut(|it| {
            if !matches!(it.id.as_str(), "builtin" | "claude-code") {
                return true;
            }
            if placed {
                return false;
            }
            placed = true;
            *it = HelperChoice {
                id: WORKER_ID.into(),
                name: String::new(),
                on: true,
            };
            true
        });
        for (key, patch) in self.providers {
            let entry = config.providers.entry(key).or_default();
            patch.apply(entry);
        }
        // An earlier version always wrote one, also without a choice of the user.
        let mut usual = config.clone();
        usual.order.clear();
        if earlier && config.names() == usual.names() {
            config.order.clear();
        }
        config
    }

    fn from_config(config: &Config) -> Self {
        let defaults = Config::default();
        let blank = Provider::default();
        // Without a choice of the user, the recommended one counts, which can change.
        let order = if config.order.is_empty() {
            Vec::new()
        } else {
            config.names().into_iter().map(String::from).collect()
        };
        let followed = config.followed();
        let mut providers = BTreeMap::new();
        for (key, provider) in &config.providers {
            if let Some(default) = defaults.providers.get(key) {
                let mut default = default.clone();
                if let Some((_, model)) = followed.filter(|(name, _)| name == key) {
                    default.model.clone_from(model);
                }
                let diff = FileProvider::diff(provider, &default);
                if !diff.is_empty() {
                    providers.insert(key.clone(), diff);
                }
            } else {
                // Keep user-defined providers even when some fields are empty.
                providers.insert(key.clone(), FileProvider::diff(provider, &blank));
            }
        }
        Self {
            order,
            active: None,
            first: Vec::new(),
            providers,
            providers_off: config.providers_off.clone(),
            patience: (config.patience != defaults.patience).then_some(config.patience),
            knows_tray: (config.knows_tray != defaults.knows_tray).then_some(config.knows_tray),
            theme: config.theme,
            character: (config.character != defaults.character).then_some(config.character),
            language: (config.language != defaults.language)
                .then_some(config.language)
                .flatten(),
            desktop_pet: (config.desktop_pet != defaults.desktop_pet).then_some(config.desktop_pet),
            quit_on_close: (config.quit_on_close != defaults.quit_on_close)
                .then_some(config.quit_on_close),
            always_on_top: (config.always_on_top != defaults.always_on_top)
                .then_some(config.always_on_top),
            speak_failures: (config.speak_failures != defaults.speak_failures)
                .then_some(config.speak_failures),
            task_delay: (config.task_delay != defaults.task_delay).then_some(config.task_delay),
            worker_claude: config.worker_claude.then_some(true),
            worker_model: (config.worker_model != defaults.worker_model)
                .then(|| config.worker_model.clone()),
            task_models: config.task_models.clone(),
            skills_off: config.skills_off.clone(),
            log_chat: config.log_chat,
            request_gap: (config.request_gap != defaults.request_gap).then_some(config.request_gap),
            remember_chat: (config.remember_chat != defaults.remember_chat)
                .then_some(config.remember_chat),
            name: config.name.clone(),
            manner: (config.manner != defaults.manner).then_some(config.manner),
            mute_hotkey: (config.mute_hotkey != defaults.mute_hotkey)
                .then(|| config.mute_hotkey.clone()),
            nexus: (config.nexus != defaults.nexus).then_some(config.nexus),
            nexus_at: (config.nexus_at != defaults.nexus_at).then(|| config.nexus_at.clone()),
            hub: (config.hub != defaults.hub).then(|| config.hub.clone()),
            helpers: config.helpers.clone(),
        }
    }
}

/// Some editors on Windows put a byte order mark before the text.
fn without_mark(text: &str) -> &str {
    text.strip_prefix('\u{feff}').unwrap_or(text)
}

/// A new file in the same directory, which can then replace this one. It can hold keys, so only the
/// user may read it.
fn create_beside(path: &Path) -> io::Result<(PathBuf, fs::File)> {
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut number = 0;
    loop {
        let new = path.with_extension(format!("{}-{number}.tmp", std::process::id()));
        match options.open(&new) {
            Err(error) if error.kind() == ErrorKind::AlreadyExists => number += 1,
            file => return Ok((new, file?)),
        }
    }
}

fn stage_json(path: &Path, value: &impl Serialize) -> Result<PathBuf, Error> {
    let failed = |step: &str, error: &dyn std::error::Error| {
        log::error!(
            "cannot {step} for the settings in {}: {error}",
            path.display()
        );
    };
    if let Some(directory) = path.parent() {
        fs::create_dir_all(directory).inspect_err(|error| failed("make the folder", error))?;
    }
    let (temporary, file) =
        create_beside(path).inspect_err(|error| failed("make a new file", error))?;
    if let Err(error) = serde_json::to_writer_pretty(file, value)
        .inspect_err(|error| failed("write the new file", error))
    {
        let _ = fs::remove_file(&temporary);
        return Err(error.into());
    }
    Ok(temporary)
}

fn write_json(path: &Path, value: &impl Serialize) -> Result<(), Error> {
    let temporary = stage_json(path, value)?;
    if let Err(error) = fs::rename(&temporary, path).inspect_err(|error| {
        log::error!(
            "cannot put the new file in place for the settings in {}: {error}",
            path.display()
        );
    }) {
        let _ = fs::remove_file(&temporary);
        return Err(error.into());
    }
    Ok(())
}

/// The official page where the user gets a key for this provider, by its name in the settings.
pub fn key_page(provider: &str) -> Option<&'static str> {
    let mut presets = nexus_services::presets();
    presets.find(|preset| preset.key == provider)?.key_page
}

/// The model of this provider without any choice or recommendation.
fn usual_model(provider: &str) -> &'static str {
    let mut presets = nexus_services::presets();
    let preset = presets.find(|preset| preset.key == provider);
    preset.map_or("", |preset| preset.model)
}

/// A key and the name of its entry in the system.
struct Secret {
    entry: String,
    key: String,
}

/// What the entries of the system had before they were changed. None if there was no such entry.
type Replaced = Vec<(String, Option<String>)>;

fn hand_over_one(
    keys: &dyn Keys,
    name: &str,
    all: &BTreeMap<String, Secret>,
    replaced: &mut Replaced,
) -> Result<(), Error> {
    let Secret { entry, key } = &all[name];
    let before = keys.get(entry)?;
    if before.as_ref() == Some(key) {
        return Ok(());
    }
    let same = |(other, secret): (&String, &Secret)| {
        other != name && secret.entry.to_lowercase() == entry.to_lowercase()
    };
    // Windows does not tell them apart.
    if all.iter().any(same) {
        return Err("another one has almost the same name".into());
    }
    keys.set(entry, key)?;
    let kept = keys.get(entry).and_then(|now| {
        let same = now.as_ref() == Some(key);
        same.then_some(()).ok_or("it returns another one".into())
    });
    // Not every caller undoes the others, too.
    if kept.is_ok() || put_back(keys, vec![(entry.clone(), before.clone())]).is_err() {
        replaced.push((entry.clone(), before));
    }
    kept
}

/// Undo the changes in the system.
fn put_back(keys: &dyn Keys, replaced: Replaced) -> Result<(), Error> {
    let mut result = Ok(());
    for (entry, before) in replaced.into_iter().rev() {
        let done = match before {
            Some(key) => keys.set(&entry, &key),
            None => keys.remove(&entry),
        };
        result = result.and(done);
    }
    result
}

/// The name under which the system keeps the key. It has the address of the server, so that no other
/// one gets the key, unless the address is the usual one. If a usual address ever changes, the key
/// goes to the new one. `scripts/windows-test.sh` uses it too.
fn entry(name: &str, provider: &Provider) -> String {
    let defaults = Config::default().providers;
    if defaults
        .get(name)
        .is_some_and(|usual| usual.base_url == provider.base_url)
    {
        name.into()
    } else {
        format!("{name} {}", provider.base_url)
    }
}

impl Config {
    /// Whether this is a copy for tests, which has its settings in a place of its own.
    pub fn is_test_copy() -> bool {
        std::env::var_os("NEXUS_CONFIG").is_some()
    }

    /// The debug mode writes the conversation to the log file too and keeps the requests to the models
    /// apart. While Sixer is developed, that is what is needed. One that is installed is private.
    pub fn debugs(&self) -> bool {
        self.log_chat.unwrap_or_else(Self::is_test_copy)
    }

    /// The least time between two requests to one model service. None outside of the debug mode.
    pub fn request_gap(&self) -> Option<Duration> {
        self.debugs()
            .then(|| Duration::from_secs(clamp_gap(self.request_gap).into()))
    }

    pub fn set_debug(&mut self, on: bool, gap: u32) {
        self.log_chat = Some(on);
        self.request_gap = clamp_gap(gap);
    }

    /// Where the settings are.
    pub fn path() -> Result<PathBuf, Error> {
        if let Some(path) = std::env::var_os("NEXUS_CONFIG") {
            return Ok(std::path::absolute(path)?);
        }
        Self::usual_path()
    }

    /// Where the MCP servers are, beside the settings file.
    pub fn mcp_path() -> Result<PathBuf, Error> {
        Ok(mcp_path(&Self::path()?))
    }

    fn usual_path() -> Result<PathBuf, Error> {
        let directory = dirs::config_dir().ok_or("no configuration directory")?;
        Ok(directory.join("nexus").join("config.json"))
    }

    fn keys(path: &Path) -> Option<Box<dyn Keys>> {
        let usual = Self::usual_path().is_ok_and(|usual| usual == path);
        keys::of(path, usual)
    }

    /// Read the settings. Without a file, use the defaults.
    pub fn load() -> Result<Self, Error> {
        let path = Self::path()?;
        Self::read(&path, Self::keys(&path).as_deref())
            .map_err(|error| format!("{}: {error}", path.display()).into())
    }

    /// The key that the system keeps for this provider at this address.
    pub fn saved_key(name: &str, base_url: &str) -> Option<String> {
        let provider = Provider {
            base_url: base_url.into(),
            ..Provider::default()
        };
        let keys = Self::keys(&Self::path().ok()?)?;
        let key = keys.get(&entry(name, &provider)).inspect_err(|error| {
            log::warn!("cannot read the key of {name} for the address on the page: {error}");
        });
        key.ok().flatten()
    }

    /// Take the tasks of this hub from now on, or with the default one, of none.
    pub fn pair(&mut self, hub: Hub) {
        self.hub = hub;
        self.unread.remove(Hub::TOKEN);
        self.entered.insert(Hub::TOKEN.into());
    }

    /// The user has ended this pairing, and that is saved, so the system need not keep its token.
    pub fn forget_token(hub: &Hub) {
        let keys = Self::path().ok().and_then(|path| Self::keys(&path));
        if let Some(keys) = keys
            && let Err(error) = keys.remove(&hub.entry())
        {
            log::warn!("the system still has the token of the old hub: {error}");
        }
    }

    /// Read the settings again. Keys that the system does not hand out right now stay as they are,
    /// and if `mcp.json` became unreadable the in-memory servers stay active.
    pub fn reload(&self) -> Result<Self, Error> {
        let mut new = Self::load()?;
        new.keep_on_reload(self);
        Ok(new)
    }

    fn keep_on_reload(&mut self, old: &Self) {
        self.keep_unread(old);
        self.recommend(old.recommended.clone());
        if self.mcp_problem.is_some() && !old.tool_servers.is_empty() {
            self.tool_servers = old.tool_servers.clone();
        }
    }

    fn keep_unread(&mut self, old: &Self) {
        let old = old.secrets();
        let unread = self.unread.clone();
        self.each_secret(|name, entry, key| {
            // The same entry also means the same server.
            if unread.contains(name)
                && let Some(old) = old.get(name)
                && old.entry == entry
            {
                key.clone_from(&old.key);
            }
        });
    }

    /// Look at all keys, or change them: the name for `unread`, the entry of the system, and the key.
    fn each_secret(&mut self, mut look: impl FnMut(&str, String, &mut String)) {
        for (name, provider) in &mut self.providers {
            look(name, entry(name, provider), &mut provider.api_key);
        }
        for (name, server) in &mut self.tool_servers {
            server.each_secret(name, &mut look);
        }
        if self.hub.is_paired() {
            look(Hub::TOKEN, self.hub.entry(), &mut self.hub.token);
        }
    }

    fn secrets(&self) -> BTreeMap<String, Secret> {
        let mut all = BTreeMap::new();
        self.clone().each_secret(|name, entry, key| {
            let key = std::mem::take(key);
            all.insert(name.into(), Secret { entry, key });
        });
        all
    }

    /// The keys that are not empty.
    fn given(&self) -> BTreeMap<String, String> {
        let secrets = self.secrets().into_iter();
        let given = secrets.filter(|(_, secret)| !secret.key.is_empty());
        given.map(|(name, secret)| (name, secret.key)).collect()
    }

    fn read(path: &Path, keys: Option<&dyn Keys>) -> Result<Self, Error> {
        let mut config = FileConfig::read(path)?.into_config();
        let mcp = mcp_path(path);
        #[cfg(unix)]
        if mcp.exists() {
            restrict_permissions(&mcp);
        }
        // Without one, `mcp.json` is not written below.
        let mut layout = None;
        match mcp_file::read(&mcp) {
            Ok(Some(doc)) => {
                config.tool_servers = doc.servers;
                layout = Some(doc.layout);
            }
            Ok(None) => {}
            Err(error) => {
                log::warn!("cannot read {}: {}", mcp.display(), error.log);
                config.mcp_problem = Some(format!("{}: {}", mcp.display(), error.user));
            }
        }
        config.look_for_login(|| match keys {
            Some(keys) => login::load(keys),
            None => Logins::in_file(path).load(),
        });
        let in_file = config.given();
        let Some(keys) = keys else {
            return Ok(config);
        };
        let mut unread = BTreeSet::new();
        config.each_secret(|name, entry, key| {
            if !key.is_empty() {
                return;
            }
            match keys.get(&entry) {
                Ok(found) => *key = found.unwrap_or_default(),
                Err(error) => {
                    log::warn!("the system does not hand out the key of {name}: {error}");
                    unread.insert(name.into());
                }
            }
        });
        config.unread = unread;
        // From an earlier version, or written there by the user.
        let stay = if !in_file.is_empty() {
            config.hand_over(keys, &in_file, &mut Vec::new())?
        } else {
            BTreeSet::new()
        };
        if stay.len() < in_file.len() {
            match config.write_files(path, layout.as_ref(), |name| stay.contains(name)) {
                Ok(()) => log::info!("moved keys from the settings file to the system"),
                Err(error) => {
                    let count = in_file.len() - stay.len();
                    log::warn!(
                        "{count} keys are in the system now, but also still in the file: {error}"
                    );
                }
            }
        }
        Ok(config)
    }

    /// Tell the providers that use the plan of the account whether it is signed in.
    fn look_for_login(&mut self, load: impl FnOnce() -> Result<Login, Error>) {
        let mut users = self.providers.values_mut().filter(|it| it.plan).peekable();
        if users.peek().is_none() {
            return;
        }
        // If it cannot be read right now, the next request tells why.
        let signed_in = load().map_or_else(
            |error| {
                log::warn!("the system does not hand out the ChatGPT account: {error}");
                Some(0)
            },
            |login| login.session(),
        );
        users.for_each(|provider| provider.signed_in = signed_in);
    }

    /// Let the plan of the account pay for this provider, or its key. Only the user decides this. With
    /// the models that the account offers, one that it lacks becomes the first of them, both for the
    /// conversation and for the tasks.
    pub fn use_plan(&mut self, name: &str, on: bool, models: Option<&[String]>) {
        let Some(provider) = self.providers.get_mut(name) else {
            return;
        };
        provider.plan = on;
        let Some((first, others)) = models.and_then(<[String]>::split_first) else {
            return;
        };
        let tasks = self.task_models.as_mut();
        // Without a model of their own, the tasks use that of the conversation.
        let own = tasks.and_then(|tasks| tasks.models.get_mut(name));
        let own = own.filter(|model| !model.is_empty());
        let gone = |model: &String| model != first && !others.contains(model);
        if let Some(own) = own.filter(|model| gone(model)) {
            own.clone_from(first);
        }
        if gone(&provider.model) {
            self.set_model(name, first);
        }
    }

    /// After an error, the files and the system have what they had before.
    pub fn save(&self) -> Result<(), Error> {
        let path = Self::path()?;
        self.write(&path, Self::keys(&path).as_deref())
    }

    /// Save the settings and go on with what is saved: the system may have a key for a server that was
    /// in use before.
    pub fn save_and_reload(&mut self) -> Result<(), Error> {
        let path = Self::path()?;
        self.write_and_read(&path, Self::keys(&path).as_deref())
    }

    fn write_and_read(&mut self, path: &Path, keys: Option<&dyn Keys>) -> Result<(), Error> {
        self.write(path, keys)?;
        // They are saved, also if they cannot be read right now.
        if let Ok(mut saved) = Self::read(path, keys) {
            saved.keep_on_reload(self);
            *self = saved;
        }
        Ok(())
    }

    fn write(&self, path: &Path, keys: Option<&dyn Keys>) -> Result<(), Error> {
        let disk_config = FileConfig::read(path)?;
        let mcp = mcp_path(path);
        let doc = if self.mcp_problem.is_some() {
            // Never overwrite `mcp.json` when this config was loaded with a broken one, even if the
            // user has since repaired the file on disk.
            None
        } else {
            match mcp_file::read(&mcp) {
                Ok(None) if !self.tool_servers.is_empty() => Some(McpDoc::default()),
                Ok(doc) => doc,
                Err(error) => {
                    log::warn!("cannot read {}: {}", mcp.display(), error.log);
                    return Err(format!("{}: {}", mcp.display(), error.user).into());
                }
            }
        };
        // Without a layout, `mcp.json` is not written.
        let (servers, layout) = doc.map(|doc| (doc.servers, doc.layout)).unzip();
        let layout = layout.as_ref();
        let Some(keys) = keys else {
            return self.write_files(path, layout, |_| true);
        };
        let mut disk = disk_config.into_config();
        disk.tool_servers = servers.unwrap_or_default();
        let in_file = disk.given();
        let mut replaced = Vec::new();
        let to_hand_over = if layout.is_some() {
            self.clone()
        } else {
            let mut only_providers = self.clone();
            only_providers.tool_servers.clear();
            only_providers
        };
        let result = to_hand_over
            .hand_over(keys, &in_file, &mut replaced)
            .and_then(|stay| self.write_files(path, layout, |name| stay.contains(name)));
        let Err(error) = result else {
            return Ok(());
        };
        let count = replaced.len();
        if let Err(problem) = put_back(keys, replaced) {
            log::error!(
                "the settings are not saved, and not all of the {count} keys that were changed for it are back: {problem}"
            );
            return Err(tr!(
                "{error}。原来的密钥也没能全部恢复，请检查后重新填",
                "{error}. Not all old keys could be restored either. Please check them and enter them again"
            )
            .into());
        }
        Err(error)
    }

    /// Let the system keep the keys. Returns the names of those that have to stay in the file,
    /// because the system does not take them. Only a new key that it does not take is an error.
    fn hand_over(
        &self,
        keys: &dyn Keys,
        in_file: &BTreeMap<String, String>,
        replaced: &mut Replaced,
    ) -> Result<BTreeSet<String>, Error> {
        let mut stay = BTreeSet::new();
        let all = self.secrets();
        for (name, secret) in &all {
            if secret.key.is_empty() {
                continue;
            }
            let Err(error) = hand_over_one(keys, name, &all, replaced) else {
                continue;
            };
            let (old, new) = (
                in_file.get(name) == Some(&secret.key),
                self.entered.contains(name),
            );
            let then = match (old, new) {
                (true, _) => "it stays in the file",
                (_, true) => "nothing is saved",
                _ => "it is not kept",
            };
            log::warn!("the system does not take the key of {name}, {then}: {error}");
            if old {
                stay.insert(name.clone());
            } else if new {
                return Err(tr!(
                    "系统没能保存密钥：{error}",
                    "The system could not save the key: {error}"
                )
                .into());
            }
        }
        Ok(stay)
    }

    fn with_keys_matching(&self, with_key: impl Fn(&str) -> bool) -> Self {
        let mut config = self.clone();
        config.each_secret(|name, _, key| {
            if !with_key(name) {
                key.clear();
            }
        });
        config
    }

    /// Write `config.json` (and `mcp.json`, if there is a layout for it) with the keys of these names
    /// only. Either all target files are updated, or none are changed.
    fn write_files(
        &self,
        path: &Path,
        layout: Option<&McpLayout>,
        with_key: impl Fn(&str) -> bool,
    ) -> Result<(), Error> {
        let config = self.with_keys_matching(with_key);
        let file_config = FileConfig::from_config(&config);
        let failed = |step: &str, error: &dyn std::error::Error| {
            log::error!(
                "cannot {step} for the settings in {}: {error}",
                path.display()
            );
        };
        if let Some(directory) = path.parent() {
            fs::create_dir_all(directory).inspect_err(|error| failed("make the folder", error))?;
        }
        let Some(layout) = layout else {
            return write_json(path, &file_config);
        };
        let mcp = mcp_path(path);
        let old_mcp = match fs::read(&mcp) {
            Ok(bytes) => Some(bytes),
            Err(error) if error.kind() == ErrorKind::NotFound => None,
            Err(error) => {
                failed("read the old mcp.json", &error);
                return Err(error.into());
            }
        };
        let doc = McpDoc {
            servers: config.tool_servers,
            layout: layout.clone(),
        };
        let tmp_config = stage_json(path, &file_config)?;
        let tmp_mcp = match stage_json(&mcp, &doc.to_value()?) {
            Ok(tmp) => tmp,
            Err(error) => {
                let _ = fs::remove_file(&tmp_config);
                return Err(error);
            }
        };
        if let Err(error) = fs::rename(&tmp_mcp, &mcp) {
            failed("put the new mcp.json in place", &error);
            let _ = fs::remove_file(&tmp_mcp);
            let _ = fs::remove_file(&tmp_config);
            return Err(error.into());
        }
        if let Err(error) = fs::rename(&tmp_config, path) {
            failed("put the new file in place", &error);
            let _ = fs::remove_file(&tmp_config);
            let restore: io::Result<()> = match old_mcp {
                Some(bytes) => create_beside(&mcp).and_then(|(restore, mut file)| {
                    if let Err(err) = io::Write::write_all(&mut file, &bytes)
                        .and_then(|()| fs::rename(&restore, &mcp))
                    {
                        let _ = fs::remove_file(&restore);
                        return Err(err);
                    }
                    Ok(())
                }),
                None => fs::remove_file(&mcp),
            };
            if let Err(rollback) = restore {
                let mcp_name = mcp.display();
                log::error!("cannot restore {mcp_name}: {rollback}");
                return Err(tr!(
                    "{error}。{mcp_name} 也没能恢复成原来的内容：{rollback}",
                    "{error}. {mcp_name} could not be restored either: {rollback}"
                )
                .into());
            }
            return Err(error.into());
        }
        Ok(())
    }

    /// The names of all providers, in the order to ask them.
    pub fn names(&self) -> Vec<&str> {
        let chosen = self.order.iter().map(String::as_str);
        let usual = nexus_services::presets().map(|preset| preset.key);
        let others = self.providers.keys().map(String::as_str);
        let recommended = self.followed().map(|(name, _)| name.as_str());
        let mut names = Vec::new();
        for name in chosen.chain(recommended).chain(usual).chain(others) {
            if self.providers.contains_key(name) && !names.contains(&name) {
                names.push(name);
            }
        }
        names
    }

    /// Use these from now on, as far as the user has chosen nothing. They are not saved.
    pub fn recommend(&mut self, new: Recommended) {
        if self.recommended == new {
            return;
        }
        if let Some((name, model)) = self.followed().cloned()
            && let Some(provider) = self.providers.get_mut(&name)
            && provider.model == model
        {
            provider.model = usual_model(&name).into();
        }
        self.recommended = new;
        if let Some((name, model)) = self.followed().cloned()
            && let Some(provider) = self.providers.get_mut(&name)
            && provider.model == usual_model(&name)
        {
            provider.model = model;
        }
    }

    /// The recommended model of the conversation, while the user has not chosen one.
    fn followed(&self) -> Option<&(String, String)> {
        let chat = self.recommended.chat.as_ref();
        chat.filter(|(name, _)| self.order.is_empty() && self.is_usual(name))
    }

    /// The same for the built-in worker, which otherwise uses those of the conversation.
    fn followed_by_tasks(&self) -> Option<&(String, String)> {
        let tasks = self.recommended.tasks.as_ref();
        tasks.filter(|(name, _)| self.task_models.is_none() && self.is_usual(name))
    }

    /// Whether this provider is at its usual address. Another one may not have its models.
    fn is_usual(&self, name: &str) -> bool {
        let mut presets = nexus_services::presets();
        let provider = self.providers.get(name);
        presets.any(|it| it.key == name && provider.is_some_and(|own| own.base_url == it.address))
    }

    /// The user has chosen this one, so the recommended one does not count any more.
    fn set_model(&mut self, name: &str, model: &str) {
        let followed = self.followed().is_some_and(|(other, _)| other == name);
        if let Some(provider) = self.providers.get_mut(name)
            && provider.model != model
        {
            provider.model = model.into();
            if followed {
                self.order = self.names().into_iter().map(String::from).collect();
            }
        }
    }

    /// Ask this model first in the conversation.
    pub fn choose_model(&mut self, name: &str, model: &str) {
        if self.providers.contains_key(name) {
            self.set_model(name, model.trim());
            self.turn_provider(name, true);
            self.move_provider(name, 0);
        }
    }

    /// Ask this model first for tasks, which no longer follow the conversation then.
    pub fn choose_task_model(&mut self, name: &str, model: &str) {
        if self.providers.contains_key(name) {
            self.follow_chat(false);
            self.set_task_model(name, model);
            self.turn_task_provider(name, true);
            self.move_task_provider(name, 0);
        }
    }

    /// Put a provider at this place of [`Config::names`].
    pub fn move_provider(&mut self, name: &str, to: usize) {
        let mut names = self.names();
        let Some(from) = names.iter().position(|other| *other == name) else {
            return;
        };
        let name = names.remove(from);
        names.insert(to.min(names.len()), name);
        self.order = names.into_iter().map(String::from).collect();
    }

    pub fn turn_provider(&mut self, name: &str, on: bool) {
        if on {
            self.providers_off.remove(name);
        } else if self.providers.contains_key(name) {
            self.providers_off.insert(name.into());
        }
    }

    /// Who answers, with their names and in the order to ask them. Those that lack something or are
    /// turned off are left out.
    pub fn line(&self) -> Vec<(&str, &Provider)> {
        let all = self.names().into_iter();
        let all = all.map(|name| (name, &self.providers[name]));
        all.filter(|(name, provider)| provider.is_ready() && !self.providers_off.contains(*name))
            .collect()
    }

    pub fn follows_chat(&self) -> bool {
        match &self.task_models {
            Some(tasks) => tasks.follow,
            None => self.followed_by_tasks().is_none(),
        }
    }

    /// Snapshot the chat choices only once. Following again keeps the independent list. What is not set
    /// up yet is no choice.
    pub fn follow_chat(&mut self, follow: bool) {
        let recommended = self.followed_by_tasks().is_some();
        // It was made only to follow, so there is no list yet.
        let blank = |tasks: &TaskModels| *tasks == TaskModels::default();
        if let Some(tasks) = self.task_models.as_mut().filter(|it| follow || !blank(it)) {
            tasks.follow = follow;
        } else if follow && recommended {
            self.task_models = Some(TaskModels::default());
        } else if !follow {
            let mut known = self.clone();
            // A key that cannot be read right now is there again later.
            for name in &self.unread {
                if let Some(provider) = known.providers.get_mut(name) {
                    provider.api_key = "unread".into();
                }
            }
            let known = known.task_view();
            let line = known.line();
            self.task_models = Some(TaskModels {
                follow: false,
                order: known.names().into_iter().map(String::from).collect(),
                enabled: line.iter().map(|(key, _)| (*key).into()).collect(),
                models: line
                    .iter()
                    .map(|(key, provider)| ((*key).into(), provider.model.clone()))
                    .collect(),
            });
        }
    }

    /// Resolve task overrides before checking readiness. Newly added providers start off.
    pub fn task_view(&self) -> Self {
        let mut view = self.clone();
        if let Some(tasks) = self.task_models.as_ref().filter(|t| !t.follow) {
            view.order.clone_from(&tasks.order);
            view.providers_off.clear();
            for (key, provider) in &mut view.providers {
                if !tasks.enabled.contains(key) {
                    view.providers_off.insert(key.clone());
                }
                if let Some(model) = tasks.models.get(key).filter(|model| !model.is_empty()) {
                    provider.model.clone_from(model);
                }
            }
        } else if let Some((name, model)) = self.followed_by_tasks() {
            view.order = view.names().into_iter().map(String::from).collect();
            view.move_provider(name, 0);
            view.set_model(name, model);
        }
        view
    }

    /// Snapshot the current choices on the first task edit, including on a worker-only install.
    fn own_tasks(&mut self) {
        if self.task_models.as_ref().is_none_or(|tasks| tasks.follow) {
            self.follow_chat(false);
        }
    }

    pub fn move_task_provider(&mut self, key: &str, to: usize) {
        self.own_tasks();
        let mut view = self.task_view();
        view.move_provider(key, to);
        if let Some(tasks) = self.task_models.as_mut().filter(|t| !t.follow) {
            tasks.order = view.order;
        }
    }

    pub fn turn_task_provider(&mut self, key: &str, on: bool) {
        self.own_tasks();
        if let Some(tasks) = self.task_models.as_mut().filter(|t| !t.follow)
            && let Some(provider) = self.providers.get(key)
        {
            if on {
                tasks.enabled.insert(key.into());
                let model = tasks.models.entry(key.into()).or_default();
                if model.is_empty() {
                    model.clone_from(&provider.model);
                }
            } else {
                tasks.enabled.remove(key);
            }
        }
    }

    pub fn set_task_model(&mut self, key: &str, model: &str) {
        self.own_tasks();
        if let Some(tasks) = self.task_models.as_mut().filter(|t| !t.follow)
            && self.providers.contains_key(key)
        {
            tasks.models.insert(key.into(), model.trim().into());
        }
    }

    /// Models that cannot use tools while thinking do not think for tasks.
    pub fn task_line(&self) -> Vec<Provider> {
        let mut line: Vec<_> = self
            .task_view()
            .line()
            .into_iter()
            .map(|(_, p)| p.clone())
            .collect();
        for provider in &mut line {
            if provider.thinks().chat_only {
                provider.thinking = Some(false);
            }
        }
        line
    }

    /// For the log: the providers that are not in this line, and why each is not asked.
    pub fn not_asked(&self, line: &[Provider]) -> String {
        let why = |name: &str| {
            let provider = &self.providers[name];
            let why = if self.providers_off.contains(name) {
                "turned off"
            } else if !provider.is_ready() {
                "not set up"
            } else if !line.iter().any(|other| other.name == provider.name) {
                "not chosen"
            } else {
                return None;
            };
            Some(format!("{} {why}", provider.name))
        };
        let all: Vec<_> = self.names().into_iter().filter_map(why).collect();
        if all.is_empty() {
            "none".into()
        } else {
            all.join(", ")
        }
    }

    /// Take over what the user edited. An empty key stands for the saved one, and `extra` is not
    /// for editing. The servers with tools are replaced by the new ones.
    pub fn update(&mut self, mut new: Self) {
        let old = self.secrets();
        for (name, server) in &mut new.tool_servers {
            server.tidy();
            server.each_secret(name, &mut |name, entry, key| {
                let old = old.get(name).filter(|old| old.entry == entry);
                if key.is_empty() {
                    // It is unread if the system did not hand it out.
                    if let Some(old) = old {
                        key.clone_from(&old.key);
                    }
                } else if old.is_none_or(|old| old.key != *key) {
                    self.unread.remove(name);
                    self.entered.insert(name.into());
                }
            });
        }
        self.tool_servers = new.tool_servers;
        self.order = new.order;
        self.providers_off = new.providers_off;
        self.language = new.language;
        self.theme = new.theme;
        self.character = new.character;
        self.always_on_top = new.always_on_top;
        self.desktop_pet = new.desktop_pet;
        self.quit_on_close = new.quit_on_close;
        self.speak_failures = new.speak_failures;
        self.task_delay = new.task_delay.min(LONGEST_DELAY);
        self.worker_model = new.worker_model.trim().into();
        self.skills_off = new.skills_off;
        self.patience = new.patience.clamp(3, 30 * 60);
        for (key, new) in new.providers {
            let provider = self.providers.entry(key.clone()).or_default();
            let (base_url, api_key) = (new.base_url.trim(), new.api_key.trim());
            // A key must not go to another server than the one it was entered for.
            if !api_key.is_empty() || base_url != provider.base_url.trim() {
                provider.api_key = api_key.into();
                self.unread.remove(&key);
                self.entered.insert(key.clone());
            }
            provider.base_url = base_url.into();
            if new.thinking.is_some() {
                provider.thinking = new.thinking;
            }
            if !new.name.is_empty() {
                provider.name = new.name;
            }
            self.set_model(&key, new.model.trim());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};

    fn read(file: &str) -> Config {
        serde_json::from_str::<FileConfig>(file)
            .unwrap()
            .into_config()
    }

    fn written(config: &Config) -> String {
        serde_json::to_string(&FileConfig::from_config(config)).unwrap()
    }

    /// The only test that uses the logger of the process.
    #[test]
    fn the_log_tells_where_a_broken_file_is_wrong_without_its_text() {
        struct Lines(std::sync::Mutex<String>);
        static LINES: Lines = Lines(std::sync::Mutex::new(String::new()));
        impl log::Log for Lines {
            fn enabled(&self, _: &log::Metadata) -> bool {
                true
            }
            fn log(&self, record: &log::Record) {
                *self.0.lock().unwrap() += &format!("{}\n", record.args());
            }
            fn flush(&self) {}
        }
        log::set_logger(&LINES).unwrap();
        log::set_max_level(log::LevelFilter::Debug);
        let name = format!("nexus-broken-{}.json", std::process::id());
        let file = std::env::temp_dir().join(&name);
        fs::write(&file, "{\n\"providers\": \"made-up-secret\"}").unwrap();
        let error = Config::read(&file, None).unwrap_err();
        fs::remove_file(&file).unwrap();
        // This is why only the window shows the error.
        assert!(error.to_string().contains("made-up-secret"), "{error}");
        let log = LINES.0.lock().unwrap();
        assert!(
            log.contains(&format!("{name} are broken in line 2, column")),
            "{log}"
        );
        assert!(!log.contains("made-up-secret"), "{log}");
    }

    #[test]
    fn asks_the_ready_ones_in_the_order_of_the_user() {
        let mut config = read(
            r#"{"order": ["free", "gone", "claude", "free"],
                "providers": {"free": {"name": "Free", "base_url": "https://a", "model": "m"}}}"#,
        );
        let all = ["free", "claude", "deepseek", "openai", "nvidia", "custom"];
        assert_eq!(config.names(), all);
        assert!(config.line().is_empty());
        for name in ["free", "claude", "openai"] {
            config.providers.get_mut(name).unwrap().api_key = "made-up".into();
        }
        let line = |config: &Config| {
            let line = config.line().into_iter();
            line.map(|(name, _)| name.to_string()).collect::<Vec<_>>()
        };
        assert_eq!(line(&config), ["free", "claude", "openai"]);

        config.move_provider("openai", 0);
        config.move_provider("free", 2);
        config.move_provider("claude", 99);
        config.move_provider("gone", 0);
        let all = ["openai", "free", "deepseek", "nvidia", "custom", "claude"];
        assert_eq!(config.names(), all);
        assert_eq!(line(&config), ["openai", "free", "claude"]);
        assert_eq!(read(&written(&config)).names(), all);
    }

    #[test]
    fn one_that_is_off_keeps_its_key_and_its_place() {
        let mut config = Config::default();
        for name in ["claude", "openai"] {
            config.providers.get_mut(name).unwrap().api_key = "made-up".into();
        }

        let line = |config: &Config| {
            let names = config.line().into_iter().map(|(name, _)| name.to_string());
            names.collect::<Vec<_>>()
        };
        config.turn_provider("openai", false);
        config.turn_provider("gone", false);
        config = read(&written(&config));
        assert_eq!(line(&config), ["claude"]);
        assert_eq!(config.task_line()[0].name, "Claude");
        let others = "ChatGPT turned off, DeepSeek not set up, NVIDIA not set up";
        let told = config.not_asked(&config.task_line());
        assert!(
            others.split(", ").all(|other| told.contains(other)),
            "{told}"
        );
        assert!(!told.contains("Claude"), "{told}");
        assert!(config.providers["openai"].is_ready());
        config.turn_provider("openai", true);
        assert_eq!(line(&config), ["openai", "claude"]);
        assert_eq!(config.task_line()[0].name, "ChatGPT");
        let told = config.not_asked(&config.task_line());
        assert!(!told.contains("Claude"), "{told}");
        assert!(!written(&config).contains("providers_off"));
    }

    #[test]
    fn the_order_of_an_earlier_version_stays() {
        let names = |file: &str| read(file).names().join(" ");
        for (file, expected) in [
            ("{}", "deepseek openai claude nvidia custom"),
            (
                r#"{"active": "claude"}"#,
                "claude deepseek openai nvidia custom",
            ),
            (
                r#"{"active": "claude", "first": ["custom", "claude", "nvidia"]}"#,
                "custom nvidia claude deepseek openai",
            ),
            (
                r#"{"order": ["nvidia"], "active": "claude", "first": ["custom"]}"#,
                "nvidia deepseek openai claude custom",
            ),
        ] {
            assert_eq!(names(file), expected, "{file}");
            // The old names are gone after the next change.
            let saved = written(&read(file));
            assert!(!saved.contains("active") && !saved.contains("first"));
            assert_eq!(names(&saved), expected, "{file}");
        }
    }

    #[test]
    fn keys_stay_when_an_earlier_version_becomes_an_order() {
        let home = Home::new(
            "order",
            r#"{"active": "claude", "first": ["proxy"], "providers": {
                "claude": {"api_key": "sk-claude"},
                "proxy": {"name": "Proxy", "base_url": "https://p", "model": "m", "api_key": "sk-p"}
            }}"#,
        );
        let mut config = home.load();
        config.move_provider("claude", 0);
        home.save(&config).unwrap();
        assert_eq!(home.load().names()[..2], ["claude", "proxy"]);
        assert_eq!(home.key("claude"), "sk-claude");
        assert_eq!(home.key("proxy"), "sk-p");
    }

    #[test]
    fn keeps_a_key_only_for_its_server() {
        let mut config = Config::default();
        config.providers.get_mut("deepseek").unwrap().api_key = "secret".into();
        let mut new = Config::default();
        new.providers.get_mut("deepseek").unwrap().model = "other".into();
        config.update(new.clone());
        let provider = &config.providers["deepseek"];
        assert_eq!((&*provider.api_key, &*provider.model), ("secret", "other"));

        new.providers.get_mut("deepseek").unwrap().base_url = "https://example.com".into();
        config.update(new);
        assert_eq!(config.providers["deepseek"].api_key, "");
    }

    #[test]
    fn only_this_computer_needs_no_key() {
        let ready = |url: &str| {
            let provider = Provider {
                base_url: url.into(),
                model: "model".into(),
                ..Provider::default()
            };
            provider.is_ready()
        };
        assert!(ready("http://localhost:11434/v1") && ready("http://127.0.0.1/v1"));
        for url in [
            "http://localhost.example.org/v1",
            "http://127.0.0.1.example.org/v1",
            "http://localhost@example.org/v1",
            "http://localhost:80@example.org/v1",
        ] {
            assert!(!ready(url), "{url}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn nobody_else_can_read_the_file_and_other_files_stay() {
        use std::os::unix::fs::PermissionsExt;
        let home = Home::new("private", "{}");
        let other = home.path.with_extension("tmp");
        fs::write(&other, "of somebody else").unwrap();
        fs::set_permissions(&other, fs::Permissions::from_mode(0o644)).unwrap();
        Config::default().write(&home.path, None).unwrap();
        let mode = fs::metadata(&home.path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        assert_eq!(fs::read_to_string(other).unwrap(), "of somebody else");

        // A failure leaves nothing behind.
        let directory = home.path.with_file_name("directory");
        fs::create_dir_all(directory.join("full")).unwrap();
        assert!(
            Config::default()
                .write_files(&directory, None, |_| true)
                .is_err()
        );
        assert_eq!(
            fs::read_dir(home.path.parent().unwrap()).unwrap().count(),
            3
        );
    }

    #[test]
    fn the_key_never_pays_for_the_plan() {
        let mut home = Home::new(
            "plan",
            r#"{"providers": {"openai": {"api_key": "sk-old"}}}"#,
        );
        let mut config = home.load();
        assert_eq!(config.line().len(), 1);
        config.use_plan("openai", true, Some(&["gpt-6.2-sol".into()]));
        home.save(&config).unwrap();
        // Nobody is signed in, and the key is still there for later.
        let config = home.load();
        assert!(config.line().is_empty());
        assert_eq!(home.key("openai"), "sk-old");

        let login = r#"{"refresh_token": "made-up", "plan_allowed": true}"#;
        let entries = &mut home.memory.entries;
        let old = entries
            .get_mut()
            .insert("chatgpt account".into(), login.into());
        assert!(old.is_none());
        let mut config = home.load();
        assert_eq!(config.line()[0].1.model, "gpt-6.2-sol");
        assert_eq!(config.task_line().len(), 1);
        assert!(!home.text().contains("made-up"));
        // What is edited on the page leaves the choice as it is.
        config.update(home.load());
        assert!(config.providers["openai"].plan);
        config.use_plan("openai", false, None);
        home.save(&config).unwrap();
        assert!(!home.text().contains("plan"));
        assert!(!home.load().providers["openai"].plan);

        // Another address gets neither the account nor, by surprise, the key.
        let mut other = config.providers["openai"].clone();
        (other.plan, other.signed_in) = (true, Some(1));
        assert!(other.is_ready());
        other.base_url = "https://example.com/v1".into();
        assert!(!other.is_ready());
    }

    #[test]
    fn the_plan_replaces_only_models_that_it_lacks() {
        let mut config = Config::default();
        config.providers.get_mut("openai").unwrap().api_key = "made-up".into();
        config.follow_chat(false);
        let models = |config: &Config| {
            let task = config.task_view().providers["openai"].model.clone();
            (config.providers["openai"].model.clone(), task)
        };
        let both = |chat: &str, task: &str| (chat.to_string(), task.to_string());
        let old = config.providers["openai"].model.clone();
        // Nobody knows what the account offers.
        config.use_plan("openai", true, None);
        assert_eq!(models(&config), both(&old, &old));
        let offered = ["b".to_string(), "a".to_string()];
        config.use_plan("openai", true, Some(&offered));
        assert_eq!(models(&config), both("b", "b"));
        config.set_task_model("openai", "a");
        config.use_plan("openai", true, Some(&offered));
        assert_eq!(models(&config), both("b", "a"));
    }

    #[test]
    fn asks_for_a_key_only_where_one_is_needed() {
        let mut config = Config::default();
        assert!(!config.providers["deepseek"].is_ready());
        config.providers.get_mut("deepseek").unwrap().api_key = "secret".into();
        assert!(config.providers["deepseek"].is_ready());

        // A local service needs no key, but the name of a model.
        assert!(!config.providers["custom"].is_ready());
        config.providers.get_mut("custom").unwrap().model = "qwen".into();
        assert!(config.providers["custom"].is_ready());
    }

    #[test]
    fn default_config_saves_empty_object() {
        let saved = serde_json::to_value(FileConfig::from_config(&Config::default())).unwrap();
        assert_eq!(saved, json!({}));
    }

    #[test]
    fn saves_only_changed_fields_and_keeps_defaults_on_reload() {
        let mut config = Config::default();
        config.providers.get_mut("deepseek").unwrap().api_key = "sk-test".into();
        config.patience = 20;
        config.knows_tray = true;
        config.language = Some(Language::English);

        let saved = serde_json::to_value(FileConfig::from_config(&config)).unwrap();
        assert_eq!(
            saved,
            json!({
                "providers": {
                    "deepseek": {
                        "api_key": "sk-test"
                    }
                },
                "patience": 20,
                "knows_tray": true,
                "language": "en"
            })
        );

        let reloaded: FileConfig = serde_json::from_value(saved).unwrap();
        let reloaded = reloaded.into_config();
        let defaults = Config::default();
        assert_eq!(reloaded.names(), defaults.names());
        assert_eq!(reloaded.patience, 20);
        assert!(reloaded.knows_tray);
        assert_eq!(reloaded.language, Some(Language::English));
        let ds = &reloaded.providers["deepseek"];
        assert_eq!(ds.api_key, "sk-test");
        assert_eq!(ds.model, defaults.providers["deepseek"].model);
        assert_eq!(ds.base_url, defaults.providers["deepseek"].base_url);
        assert_eq!(ds.extra, defaults.providers["deepseek"].extra);
        assert_eq!(
            reloaded.providers["openai"].model,
            defaults.providers["openai"].model
        );
    }

    #[test]
    fn another_address_gets_only_the_fields_of_the_user() {
        let sent = |file: Value| {
            let file: FileConfig = serde_json::from_value(file).unwrap();
            let config = file.into_config();
            // Saving and reading it again changes nothing.
            let saved = serde_json::to_value(FileConfig::from_config(&config)).unwrap();
            let again: FileConfig = serde_json::from_value(saved).unwrap();
            assert_eq!(again.into_config().providers, config.providers);
            let of = |name: &str| config.providers[name].request_extra();
            [of("deepseek"), of("openai")]
        };
        let own = json!({"thinking": {"type": "disabled"}});
        let effort = json!({"reasoning_effort": "none"});
        assert_eq!(sent(json!({})), [own.clone(), effort.clone()]);

        let proxy = json!({"base_url": "https://proxy.example/v1", "model": "m"});
        let both =
            |one: &Value, two: &Value| json!({"providers": {"deepseek": one, "openai": two}});
        assert_eq!(sent(both(&proxy, &proxy)), [json!({}), json!({})]);
        let with = |extra: &Value| {
            let mut proxy = proxy.clone();
            proxy["extra"] = extra.clone();
            proxy
        };
        assert_eq!(
            sent(both(&with(&own), &with(&effort))),
            [own.clone(), effort.clone()]
        );

        let none = with(&json!({}));
        assert_eq!(sent(both(&none, &none)), [json!({}), json!({})]);

        // The same after a change on the page, and after the way back.
        let mut config = Config::default();
        for (url, expected) in [("https://proxy.example/v1", json!({})), ("", own)] {
            let mut new = Config::default();
            if !url.is_empty() {
                new.providers.get_mut("deepseek").unwrap().base_url = url.into();
            }
            config.update(new);
            assert_eq!(config.providers["deepseek"].request_extra(), expected);
        }
    }

    #[test]
    fn legacy_full_config_reads_without_losing_keys_or_edits() {
        let legacy = json!({
            "active": "deepseek",
            "providers": {
                "deepseek": {
                    "name": "DeepSeek",
                    "base_url": "https://api.deepseek.com",
                    "model": "deepseek-flash",
                    "api_key": "sk-legacy",
                    "extra": {"thinking": {"type": "disabled"}}
                },
                "openai": {
                    "name": "ChatGPT",
                    "base_url": "https://api.openai.com/v1",
                    "model": "gpt-custom",
                    "api_key": "",
                    "extra": {"reasoning_effort": "none"}
                },
                "claude": {
                    "name": "Claude",
                    "base_url": "https://api.anthropic.com/v1",
                    "model": "claude-haiku-5-5",
                    "api_key": "",
                    "extra": {"temperature": 0.2}
                },
                "custom": {
                    "name": "自定义",
                    "base_url": "http://localhost:11434/v1",
                    "model": "",
                    "api_key": "",
                    "extra": {}
                },
                "proxy": {
                    "name": "My Proxy",
                    "base_url": "https://proxy.example/v1",
                    "model": "my-model",
                    "api_key": "sk-proxy",
                    "extra": {"seed": 7}
                }
            },
            "patience": 12,
            "knows_tray": false,
            "language": null
        });

        let loaded = serde_json::from_value::<FileConfig>(legacy)
            .unwrap()
            .into_config();
        assert_eq!(loaded.providers["deepseek"].api_key, "sk-legacy");
        assert_eq!(loaded.providers["openai"].model, "gpt-custom");
        assert_eq!(
            loaded.providers["claude"].extra,
            json!({"temperature": 0.2})
        );
        assert_eq!(loaded.providers["proxy"].name, "My Proxy");
        assert_eq!(loaded.providers["proxy"].api_key, "sk-proxy");
        assert_eq!(loaded.providers["proxy"].extra, json!({"seed": 7}));
        assert_eq!(loaded.language, None);

        // Saving again strips untouched defaults while preserving all keys, edits and custom providers.
        // Fields in `extra` count as written by the user.
        let resaved = serde_json::to_value(FileConfig::from_config(&loaded)).unwrap();
        assert_eq!(
            resaved,
            json!({
                "providers": {
                    "deepseek": {
                        "api_key": "sk-legacy",
                        "extra": {"thinking": {"type": "disabled"}}
                    },
                    "openai": {
                        "model": "gpt-custom",
                        "extra": {"reasoning_effort": "none"}
                    },
                    "claude": { "extra": {"temperature": 0.2} },
                    "proxy": {
                        "name": "My Proxy",
                        "base_url": "https://proxy.example/v1",
                        "model": "my-model",
                        "api_key": "sk-proxy",
                        "extra": {"seed": 7}
                    }
                }
            })
        );
    }

    #[test]
    fn request_fields_follow_the_model_and_never_leak_to_custom_endpoints() {
        let mut config = Config::default();
        for (name, off, on) in [
            (
                "deepseek",
                json!({"thinking":{"type":"disabled"}}),
                json!({"thinking":{"type":"enabled"}}),
            ),
            (
                "openai",
                json!({"reasoning_effort":"none"}),
                json!({"reasoning_effort":"low"}),
            ),
            ("claude", json!({"thinking":{"type":"disabled"}}), json!({})),
            (
                "nvidia",
                json!({"chat_template_kwargs":{"enable_thinking":false}}),
                json!({"chat_template_kwargs":{"enable_thinking":true}}),
            ),
        ] {
            let provider = config.providers.get_mut(name).unwrap();
            assert_eq!(provider.thinks().on, name == "claude");
            provider.thinking = Some(false);
            assert_eq!(provider.request_extra(), off);
            provider.thinking = Some(true);
            assert_eq!(provider.request_extra(), on);
        }
        let custom = config.providers.get_mut("custom").unwrap();
        custom.model = "claude-haiku-5-5".into();
        custom.extra = json!({"seed":42});
        assert_eq!(custom.thinks().switch, Switch::Unknown);
        assert_eq!(custom.request_extra(), custom.extra);
    }

    #[test]
    fn thinking_round_trips_without_overwriting_manual_fields() {
        let mut config = Config::default();
        let extra = json!({"temperature":0.2,"reasoning_effort":"high"});
        config.providers.get_mut("openai").unwrap().extra = extra.clone();
        assert!(config.providers["openai"].thinks().on);
        for on in [false, true] {
            let mut edit = Config::default();
            edit.providers.get_mut("openai").unwrap().thinking = Some(on);
            config.update(edit);
            let json = serde_json::to_string(&FileConfig::from_config(&config)).unwrap();
            config = serde_json::from_str::<FileConfig>(&json)
                .unwrap()
                .into_config();
            let provider = &config.providers["openai"];
            assert_eq!(provider.thinking, Some(on));
            assert_eq!(provider.extra, extra);
            assert_eq!(provider.request_extra().get("temperature").is_some(), !on);
            assert_eq!(
                provider.request_extra()["reasoning_effort"],
                if on { "high" } else { "none" }
            );
        }
    }

    #[test]
    fn round_trip_through_file() {
        let dir = std::env::temp_dir().join(format!("nexus-settings-test-{}", std::process::id()));
        let path = dir.join("config.json");
        let _ = fs::remove_dir_all(&dir);

        // Missing file yields defaults.
        assert_eq!(
            Config::read(&path, None).unwrap().patience,
            Config::default().patience
        );

        let mut config = Config {
            order: vec!["openai".into()],
            ..Config::default()
        };
        config.providers.get_mut("openai").unwrap().api_key = "sk-file".into();
        config.write(&path, None).unwrap();

        let raw = fs::read_to_string(&path).unwrap();
        assert!(!raw.contains("deepseek-flash"));
        assert!(!raw.contains("reasoning_effort"));

        let loaded = Config::read(&path, None).unwrap();
        assert_eq!(loaded.names()[0], "openai");
        assert_eq!(loaded.providers["openai"].api_key, "sk-file");
        assert_eq!(
            loaded.providers["openai"].model,
            Config::default().providers["openai"].model
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn switches_default_to_on_and_persist_off() {
        assert!(Config::default().always_on_top && Config::default().speak_failures);

        // An existing file without always_on_top keeps it enabled.
        let legacy: FileConfig = serde_json::from_value(json!({"patience": 15})).unwrap();
        let mut config = legacy.into_config();
        assert!(config.always_on_top);
        assert!(config.desktop_pet);

        let mut edited = config.clone();
        edited.always_on_top = false;
        edited.desktop_pet = false;
        edited.speak_failures = false;
        edited.task_delay = 0;
        config.update(edited);
        assert!(!config.always_on_top);

        let saved = serde_json::to_value(FileConfig::from_config(&config)).unwrap();
        assert_eq!(
            saved,
            json!({"patience": 15, "always_on_top": false, "desktop_pet":false, "speak_failures": false, "task_delay": 0})
        );

        let reloaded = serde_json::from_value::<FileConfig>(saved)
            .unwrap()
            .into_config();
        assert!(!reloaded.always_on_top && !reloaded.speak_failures);
        assert!(!reloaded.desktop_pet && reloaded.task_delay == 0);
    }

    #[test]
    fn legacy_settings_follow_the_system_and_only_explicit_themes_are_saved() {
        let old: FileConfig = serde_json::from_str(r#"{"language":"en"}"#).unwrap();
        let mut config = old.into_config();
        assert_eq!(config.theme, None);
        for (theme, expected) in [
            (Some(Appearance::Dark), Some("dark")),
            (Some(Appearance::Light), Some("light")),
            (None, None),
        ] {
            config.update(Config {
                theme,
                ..config.clone()
            });
            let json = serde_json::to_value(FileConfig::from_config(&config)).unwrap();
            assert_eq!(json.get("theme").map(|v| v.as_str().unwrap()), expected);
            config = serde_json::from_value::<FileConfig>(json)
                .unwrap()
                .into_config();
            assert_eq!(config.theme, theme);
            assert_eq!(config.language, Some(Language::English));
        }
    }

    #[test]
    fn closing_quits_only_if_the_user_wants_it() {
        let mut config = Config::default();
        assert!(!config.quit_on_close);
        let saved = serde_json::to_value(FileConfig::from_config(&config)).unwrap();
        assert!(saved.get("quit_on_close").is_none());

        config.update(Config {
            quit_on_close: true,
            ..config.clone()
        });
        let saved = serde_json::to_value(FileConfig::from_config(&config)).unwrap();
        assert_eq!(saved["quit_on_close"], true);
        let reloaded: FileConfig = serde_json::from_value(saved).unwrap();
        assert!(reloaded.into_config().quit_on_close);
    }

    #[test]
    fn the_debug_mode_has_an_edit_of_its_own() {
        let file = |config: &Config| serde_json::to_value(FileConfig::from_config(config)).unwrap();
        let mut config = Config::default();
        assert_eq!(file(&config), json!({}));
        for on in [false, true] {
            config.log_chat = Some(on);
            assert_eq!(config.debugs(), on);
            let gap = on.then_some(Duration::from_secs(6));
            assert_eq!(config.request_gap(), gap);
            assert_eq!(file(&config), json!({"log_chat": on}));
        }
        for (set, kept) in [(1, 5), (90, 60), (8, 8)] {
            config.set_debug(true, set);
            assert_eq!(config.request_gap, kept);
        }
        // The other settings of the page leave it alone.
        config.update(Config::default());
        assert_eq!(file(&config), json!({"log_chat": true, "request_gap": 8}));
        // A file that somebody has edited cannot go below the least.
        config.request_gap = 0;
        assert_eq!(config.request_gap(), Some(Duration::from_secs(5)));
        let read: FileConfig = serde_json::from_value(file(&config)).unwrap();
        assert_eq!(read.into_config().log_chat, Some(true));
    }

    #[test]
    fn his_name_survives_a_restart_and_the_other_settings_leave_it_alone() {
        let file = |config: &Config| serde_json::to_value(FileConfig::from_config(config)).unwrap();
        let mut config = Config {
            name: Some("小月亮".into()),
            ..Config::default()
        };
        config.update(Config::default());
        assert_eq!(file(&config), json!({"name": "小月亮"}));
        let read: FileConfig = serde_json::from_value(file(&config)).unwrap();
        assert_eq!(read.into_config().name, config.name);
        config.name = None;
        assert_eq!(file(&config), json!({}));
    }

    #[test]
    fn his_manner_survives_a_restart_and_the_other_settings_leave_it_alone() {
        let file = |config: &Config| serde_json::to_value(FileConfig::from_config(config)).unwrap();
        let read = |text: Value| {
            let file: FileConfig = serde_json::from_value(text).unwrap();
            file.into_config()
        };
        // Without it in the file, he is as before.
        let usual = read(json!({"patience": 15})).manner;
        assert_eq!(usual, Manner::default());
        assert!(usual.style == Style::Normal && usual.chime);
        let night = Quiet {
            on: false,
            from: 22 * 60,
            to: 8 * 60,
        };
        assert_eq!(usual.quiet, night);

        let mut config = Config::default();
        config.manner.style = Style::Short;
        config.update(Config::default());
        // Only what the user has changed is in the file.
        assert_eq!(file(&config), json!({"manner": {"style": "short"}}));
        config.manner.quiet.on = true;
        config.manner.chime = false;
        assert_eq!(read(file(&config)).manner, config.manner);
        let edited = json!({"manner": {"quiet": {"on": true, "from": 1500}}});
        assert_eq!(read(edited).manner.quiet.from, 60);
    }

    #[test]
    fn saves_the_choice_of_the_worker_and_a_long_patience() {
        let mut config = Config::default();
        config.update(Config {
            worker_model: " opus ".into(),
            patience: 9999,
            ..Config::default()
        });
        let saved = serde_json::to_value(FileConfig::from_config(&config)).unwrap();
        assert_eq!(saved, json!({"patience": 1800, "worker_model": "opus"}));
        let file: FileConfig = serde_json::from_value(saved).unwrap();
        let config = file.into_config();
        assert_eq!(config.worker_model, "opus");
    }

    const TOOLS: &str = r#"{"mcpServers": {
        "files": {"command": "npx", "args": ["-y", "files"], "env": {"TOKEN": "sk-env"}},
        "web": {"url": "https://a.example/mcp?token=sk-url", "enabled": false,
            "headers": {"Authorization": "sk-head"}}}}"#;

    #[test]
    fn the_system_keeps_the_keys_of_tool_servers() {
        let home = Home::with_servers("tools", TOOLS);
        let all = |config: &Config| {
            let (files, web) = (&config.tool_servers["files"], &config.tool_servers["web"]);
            assert!(files.enabled && !web.enabled && files.args == ["-y", "files"]);
            let env = files.env["TOKEN"].clone();
            [env, web.url.clone(), web.headers["Authorization"].clone()]
        };
        let expected = ["sk-env", "https://a.example/mcp?token=sk-url", "sk-head"];
        for _ in 0..2 {
            assert_eq!(all(&home.load()), expected);
            assert!(!home.text().contains("sk-"), "{}", home.text());
            assert!(!home.mcp_text().contains("sk-"), "{}", home.mcp_text());
        }
        assert!(
            home.mcp_text().contains("https://a.example/mcp?\"")
                && home.mcp_text().contains("TOKEN")
        );

        // The running program goes on with what it has, and saving loses nothing.
        let mut config = home.load();
        home.memory.locked.set(true);
        let mut locked = home.load();
        assert_eq!(locked.tool_servers["files"].env["TOKEN"], "");
        assert_eq!(locked.unread.len(), 3 + Config::default().providers.len());
        home.save(&locked).unwrap();
        locked.keep_unread(&config);
        assert_eq!(all(&locked), expected);
        home.memory.locked.set(false);
        assert_eq!(all(&home.load()), expected);

        // An empty value stands for the saved one, but not for another server.
        let mut edit = config.clone();
        let web = edit.tool_servers.get_mut("web").unwrap();
        web.headers.insert("Authorization".into(), String::new());
        config.update(edit.clone());
        assert_eq!(all(&config), expected);
        let web = edit.tool_servers.get_mut("web").unwrap();
        web.url = " https://b.example/mcp ".into();
        config.update(edit.clone());
        home.save(&config).unwrap();
        let moved = &home.load().tool_servers["web"];
        assert_eq!(
            (&*moved.url, &*moved.headers["Authorization"]),
            ("https://b.example/mcp", "")
        );

        // The arguments say which program npx really starts.
        let files = edit.tool_servers.get_mut("files").unwrap();
        files.args = vec!["-y".into(), "other".into()];
        files.env.insert("TOKEN".into(), String::new());
        config.update(edit.clone());
        assert_eq!(config.tool_servers["files"].env["TOKEN"], "");
        home.save(&config).unwrap();
        assert_eq!(home.load().tool_servers["files"].env["TOKEN"], "");

        // A new one that the system does not take is an error, and does not get into the file.
        let long = "sk-longer-than-the-system-allows";
        let files = edit.tool_servers.get_mut("files").unwrap();
        files.env.insert("TOKEN".into(), long.into());
        config.update(edit.clone());
        assert!(home.save(&config).is_err());
        assert!(!home.text().contains(long));
        assert!(!home.mcp_text().contains(long));

        edit.tool_servers.clear();
        config.update(edit);
        home.save(&config).unwrap();
        assert!(home.load().tool_servers.is_empty());
    }

    #[test]
    fn spaces_in_the_file_do_not_lose_a_key() {
        let home = Home::with_servers("spaces", &TOOLS.replace("\"npx\"", "\" npx \""));
        let mut config = home.load();
        let mut edit = home.load();
        let files = edit.tool_servers.get_mut("files").unwrap();
        files.env.insert("TOKEN".into(), String::new());
        config.update(edit);
        home.save(&config).unwrap();
        assert_eq!(home.load().tool_servers["files"].env["TOKEN"], "sk-env");
    }

    /// The keys in a system that can fail, and like Windows ignores the case of a name.
    #[derive(Default)]
    struct Memory {
        entries: RefCell<BTreeMap<String, String>>,
        locked: Cell<bool>,
        /// It says that it takes the next key, but keeps another one.
        garbles: Cell<bool>,
    }

    impl Keys for Memory {
        fn get(&self, name: &str) -> Result<Option<String>, Error> {
            if self.locked.get() {
                return Err("locked".into());
            }
            Ok(self.entries.borrow().get(&name.to_lowercase()).cloned())
        }
        fn set(&self, name: &str, key: &str) -> Result<(), Error> {
            if self.locked.get() || key.len() > 20 {
                return Err("not possible".into());
            }
            let name = name.to_lowercase();
            let key = if self.garbles.take() { "garbled" } else { key };
            self.entries.borrow_mut().insert(name, key.into());
            Ok(())
        }
        fn remove(&self, name: &str) -> Result<(), Error> {
            let old = self.entries.borrow_mut().remove(&name.to_lowercase());
            old.map(|_| ()).ok_or("no such entry".into())
        }
    }

    /// A settings file, and a system for the keys.
    struct Home {
        path: PathBuf,
        memory: Memory,
    }

    impl Home {
        fn new(name: &str, text: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("nexus-{name}-{}", std::process::id()));
            fs::create_dir_all(&dir).unwrap();
            let path = dir.join("config.json");
            fs::write(&path, text).unwrap();
            let memory = Memory::default();
            Self { path, memory }
        }
        /// With these servers in `mcp.json`.
        fn with_servers(name: &str, text: &str) -> Self {
            let home = Self::new(name, "{}");
            fs::write(mcp_path(&home.path), text).unwrap();
            home
        }
        fn text(&self) -> String {
            fs::read_to_string(&self.path).unwrap()
        }
        fn mcp_text(&self) -> String {
            fs::read_to_string(mcp_path(&self.path)).unwrap_or_default()
        }
        fn load(&self) -> Config {
            Config::read(&self.path, Some(&self.memory)).unwrap()
        }
        fn key(&self, name: &str) -> String {
            self.load().providers[name].api_key.clone()
        }
        fn save(&self, config: &Config) -> Result<(), Error> {
            config.write(&self.path, Some(&self.memory))
        }
    }

    impl Drop for Home {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(self.path.parent().unwrap());
        }
    }

    const OLD: &str = r#"{"patience": 20, "providers": {
        "deepseek": {"api_key": "sk-old"},
        "proxy": {"base_url": "https://proxy.example", "model": "m", "api_key": "sk-proxy"}}}"#;

    #[test]
    fn moves_keys_out_of_the_file_without_losing_them() {
        let home = Home::new("move", OLD);
        home.memory.locked.set(true);
        assert_eq!(home.key("deepseek"), "sk-old");
        assert_eq!(home.text(), OLD);
        home.memory.locked.set(false);
        for _ in 0..2 {
            assert_eq!(home.key("deepseek"), "sk-old");
            assert_eq!(home.key("proxy"), "sk-proxy");
            assert_eq!(home.load().patience, 20);
            assert!(!home.text().contains("sk-"));
        }
        // A key that was typed into the file replaces the saved one.
        fs::write(&home.path, OLD.replace("sk-old", "sk-new")).unwrap();
        assert_eq!(home.key("deepseek"), "sk-new");
        assert!(!home.text().contains("sk-"));
    }

    #[test]
    fn a_key_that_the_system_does_not_take_stays_in_the_file() {
        let long = "sk-longer-than-the-system-allows";
        let home = Home::new("stay", &OLD.replace("sk-old", long));
        let mut config = home.load();
        config.patience = 30;
        home.save(&config).unwrap();
        assert_eq!(
            (home.key("deepseek"), home.load().patience),
            (long.into(), 30)
        );
        assert!(!home.text().contains("sk-proxy"));

        // Without a look at the file, it would be lost.
        let text = home.text();
        fs::write(&home.path, "{").unwrap();
        assert!(home.save(&config).is_err());
        fs::write(&home.path, text).unwrap();

        // A new one does not get there.
        let mut new = Config::default();
        new.providers.get_mut("openai").unwrap().api_key = long.replace("sk", "new");
        config.update(new);
        assert!(home.save(&config).is_err());
        assert!(!home.text().contains("new-"));

        // Windows takes these two for one.
        let twins = r#"{"providers": {"openai": {"api_key": "sk-1"},
            "OpenAI": {"base_url": "https://api.openai.com/v1", "api_key": "sk-2"},
            "x": {"base_url": "https://x", "api_key": "sk-3"},
            "X": {"base_url": "https://x", "api_key": "sk-4"}}}"#;
        fs::write(&home.path, twins).unwrap();
        for _ in 0..2 {
            let keys = ["openai", "OpenAI", "x", "X"].map(|name| home.key(name));
            assert_eq!(keys, ["sk-1", "sk-2", "sk-3", "sk-4"]);
        }

        // Also if the system has one of them already.
        let one = r#"{"providers": {"y": {"base_url": "https://y", "api_key": "sk-5"}}}"#;
        fs::write(&home.path, one).unwrap();
        assert_eq!(home.key("y"), "sk-5");
        let both = r#"{"providers": {"y": {"base_url": "https://y"},
            "Y": {"base_url": "https://y", "api_key": "sk-6"}}}"#;
        fs::write(&home.path, both).unwrap();
        assert_eq!(
            (home.key("y"), home.key("Y")),
            ("sk-5".into(), "sk-6".into())
        );
        home.save(&home.load()).unwrap();
        assert_eq!(
            (home.key("y"), home.key("Y")),
            ("sk-5".into(), "sk-6".into())
        );
    }

    const LONG: &str = "sk-longer-than-the-system-allows";

    /// Saving this fails, and then nothing has changed.
    fn stays_as_it_was(home: &Home, config: &Config) {
        let before = (
            home.text(),
            home.mcp_text(),
            home.memory.entries.borrow().clone(),
        );
        let error = home.save(config).unwrap_err().to_string();
        assert!(!error.contains("sk-"));
        assert_eq!(home.text(), before.0);
        assert_eq!(home.mcp_text(), before.1);
        assert!(*home.memory.entries.borrow() == before.2);
    }

    #[test]
    fn all_keys_are_saved_or_none() {
        let home = Home::new("all", OLD);
        let mut config = home.load();
        let mut new = config.clone();
        // The system takes the first two, one of which it did not have before.
        for (name, key) in [("claude", "sk-a"), ("deepseek", "sk-b"), ("proxy", LONG)] {
            new.providers.get_mut(name).unwrap().api_key = key.into();
        }
        config.update(new);
        stays_as_it_was(&home, &config);

        let home = Home::with_servers("all-tools", TOOLS);
        let mut config = home.load();
        let headers = |a: &str, b: &str| [("A", a), ("B", b)].map(|(k, v)| (k.into(), v.into()));
        for (values, saved) in [
            (headers("sk-1", "sk-2"), true),
            (headers("sk-3", LONG), false),
        ] {
            let mut new = config.clone();
            new.tool_servers.get_mut("web").unwrap().headers = values.into();
            config.update(new);
            if saved {
                home.save(&config).unwrap();
            } else {
                stays_as_it_was(&home, &config);
            }
        }
        let web = &home.load().tool_servers["web"];
        assert_eq!(web.headers, headers("sk-1", "sk-2").into());
    }

    #[cfg(unix)]
    #[test]
    fn the_system_keeps_the_old_keys_if_the_file_cannot_be_written() {
        use std::os::unix::fs::PermissionsExt;
        let home = Home::new("read-only", OLD);
        let mut config = home.load();
        let mut new = config.clone();
        new.providers.get_mut("deepseek").unwrap().api_key = "sk-new".into();
        config.update(new);
        let directory = home.path.parent().unwrap();
        let allow =
            |mode| fs::set_permissions(directory, fs::Permissions::from_mode(mode)).unwrap();
        allow(0o500);
        stays_as_it_was(&home, &config);
        allow(0o700);
    }

    #[test]
    fn a_key_survives_while_it_is_not_in_use() {
        let home = Home::new("survive", OLD);
        let mut config = home.load();
        let old = home.text();

        // The one who goes back uses the old one at once.
        let mut other = config.clone();
        for url in ["https://other", "https://proxy.example"] {
            let proxy = other.providers.get_mut("proxy").unwrap();
            proxy.base_url = url.into();
            proxy.api_key.clear();
            other
                .write_and_read(&home.path, Some(&home.memory))
                .unwrap();
        }
        assert_eq!(other.providers["proxy"].api_key, "sk-proxy");

        // Another server does not get it, and the first one still has it if saving fails or the
        // user goes back.
        config.providers.get_mut("proxy").unwrap().base_url = "https://other".into();
        config.providers.get_mut("proxy").unwrap().api_key.clear();
        home.save(&config).unwrap();
        assert_eq!(home.key("proxy"), "");
        config.providers.get_mut("proxy").unwrap().api_key = "sk-other".into();
        home.save(&config).unwrap();
        assert_eq!(home.key("proxy"), "sk-other");
        fs::write(&home.path, &old).unwrap();
        assert_eq!(home.key("proxy"), "sk-proxy");

        // The same without the file for a while.
        fs::remove_file(&home.path).unwrap();
        home.save(&home.load()).unwrap();
        fs::write(&home.path, &old).unwrap();
        assert_eq!(home.key("proxy"), "sk-proxy");
    }

    #[test]
    fn works_on_while_the_system_does_not_hand_out_keys() {
        let home = Home::new("locked", OLD);
        let running = home.load();
        home.memory.locked.set(true);
        let mut latest = home.load();
        assert!(latest.line().is_empty());
        latest.keep_unread(&running);
        assert!(!latest.line().is_empty());
        latest.patience = 30;
        home.save(&latest).unwrap();

        let mut new = Config::default();
        new.providers.get_mut("deepseek").unwrap().api_key = "sk-typed".into();
        latest.update(new);
        assert!(home.save(&latest).is_err());

        home.memory.locked.set(false);
        assert_eq!(
            (home.load().patience, home.key("deepseek")),
            (30, "sk-old".into())
        );
    }

    #[test]
    fn an_invalid_service_cannot_be_the_first_task_choice() {
        let mut config = Config::default();
        let provider = config.providers.get_mut("claude").unwrap();
        provider.api_key = "made-up".into();
        provider.base_url = "bad-url".into();
        config.follow_chat(false);
        config.turn_task_provider("claude", true);
        assert!(config.task_line().is_empty());
    }

    #[test]
    fn a_saved_task_choice_survives_switching_off_chat() {
        let mut config = Config::default();
        for key in ["claude", "nvidia"] {
            config.providers.get_mut(key).unwrap().api_key = "made-up".into();
        }
        config.follow_chat(false);
        config.turn_task_provider("nvidia", false);
        config.set_task_model("claude", "task-only");
        config.turn_provider("claude", false);
        let saved = read(&written(&config));
        assert_eq!(saved.line()[0].0, "nvidia");
        assert_eq!(saved.task_line()[0].model, "task-only");
    }

    #[test]
    fn task_order_switches_and_models_survive_following_chat() {
        let mut config = Config::default();
        for key in ["claude", "nvidia"] {
            config.providers.get_mut(key).unwrap().api_key = "made-up".into();
        }
        config.move_provider("nvidia", 0);
        assert!(config.follows_chat());
        config.follow_chat(false);
        config.move_task_provider("claude", 0);
        config.set_task_model("claude", "separate");
        config.turn_provider("claude", false);
        config.providers.get_mut("nvidia").unwrap().model = "chat-only".into();
        assert_eq!(config.task_line()[0].model, "separate");
        assert_ne!(config.task_line()[1].model, "chat-only");
        config.turn_task_provider("nvidia", false);
        config.follow_chat(true);
        assert_eq!(config.task_line()[0].model, "chat-only");
        config = read(&written(&config));
        config.follow_chat(false);
        assert_eq!(config.task_line().len(), 1);
        assert_eq!(config.task_line()[0].model, "separate");
        config.turn_task_provider("claude", false);
        assert!(config.task_line().is_empty());
        assert_eq!(config.line()[0].0, "nvidia");
        config.turn_task_provider("nvidia", true);
        config.turn_task_provider("claude", true);
        assert_eq!(config.task_line()[0].model, "separate");
        assert_eq!(config.line().len(), 1);
    }

    #[test]
    fn a_recommended_model_counts_until_the_user_chooses() {
        let pick = |name: &str, model: &str| Some((name.to_string(), model.to_string()));
        let recommended = |chat, tasks| Recommended { chat, tasks };
        let mut config = Config::default();
        for key in ["deepseek", "openai", "claude"] {
            config.providers.get_mut(key).unwrap().api_key = "made-up".into();
        }
        let first = |line: Vec<Provider>| (line[0].name.clone(), line[0].model.clone());
        let chat = |config: &Config| {
            first(
                config
                    .line()
                    .into_iter()
                    .map(|(_, it)| it.clone())
                    .collect(),
            )
        };
        let is = |name: &str, model: &str| (name.to_string(), model.to_string());
        let before = written(&config);

        config.recommend(recommended(pick("claude", "new"), None));
        assert_eq!(chat(&config), is("Claude", "new"));
        assert_eq!(first(config.task_line()), is("Claude", "new"));
        assert_eq!(written(&config), before);
        // The other one is as before then.
        config.recommend(recommended(
            pick("openai", "newer"),
            pick("claude", "worker"),
        ));
        assert_eq!(chat(&config), is("ChatGPT", "newer"));
        assert_eq!(config.providers["claude"].model, usual_model("claude"));
        assert_eq!(first(config.task_line()), is("Claude", "worker"));
        assert!(!config.follows_chat());
        assert_eq!(config.task_line().len(), 3);
        assert_eq!(written(&config), before);
        let now = config.recommended.clone();

        // The user can still let the tasks follow, and take that back.
        let mut follows = config.clone();
        follows.follow_chat(true);
        follows = read(&written(&follows));
        follows.recommend(now.clone());
        assert_eq!(first(follows.task_line()), is("ChatGPT", "newer"));
        follows.follow_chat(false);
        assert_eq!(first(follows.task_line()), is("ChatGPT", "newer"));

        // The usual model is a choice, too, also before the recommended one is known again.
        config.choose_model("openai", usual_model("openai"));
        config.choose_task_model("deepseek", "own");
        for _ in 0..2 {
            config = read(&written(&config));
            assert_eq!(chat(&config), is("ChatGPT", usual_model("openai")));
            config.recommend(recommended(pick("claude", "new"), pick("claude", "new")));
            assert_eq!(chat(&config), is("ChatGPT", usual_model("openai")));
            assert_eq!(first(config.task_line()), is("DeepSeek", "own"));
        }

        // Nobody knows the models at another address.
        let mut moved = Config::default();
        moved.providers.get_mut("claude").unwrap().base_url = "https://proxy".into();
        moved.recommend(recommended(pick("claude", "new"), pick("gone", "new")));
        assert_eq!(moved.names(), Config::default().names());
    }

    #[test]
    fn the_built_in_worker_can_have_a_model_of_its_own() {
        let mut config = Config::default();
        config.providers.get_mut("deepseek").unwrap().api_key = "a".into();
        config.providers.get_mut("claude").unwrap().api_key = "b".into();
        let used = |config: &Config| {
            let line = config.task_line().into_iter();
            line.map(|provider| (provider.name, provider.model))
                .collect::<Vec<_>>()
        };
        let model = config.providers["deepseek"].model.clone();
        let own = config.providers["claude"].model.clone();
        let line = [("DeepSeek".into(), model.clone()), ("Claude".into(), own)];
        assert_eq!(used(&config), line);
        config.follow_chat(false);
        config.turn_task_provider("deepseek", false);
        config.set_task_model("claude", "strong");
        assert_eq!(used(&config), [("Claude".into(), "strong".into())]);
        let file = written(&config);
        config = read(&file);
        assert_eq!(used(&config), [("Claude".into(), "strong".into())]);
        config.providers.get_mut("claude").unwrap().api_key.clear();
        assert!(used(&config).is_empty());
        config.follow_chat(true);
        assert_eq!(used(&config), [("DeepSeek".into(), model)]);
        // It would think instead of using the tools.
        config.providers.get_mut("deepseek").unwrap().thinking = Some(true);
        assert!(config.line()[0].1.thinks().on);
        assert!(!config.task_line()[0].thinks().on);
    }

    #[test]
    fn corrupt_mcp_json_is_not_overwritten_and_other_settings_still_work() {
        let home = Home::new("corrupt-mcp", OLD);
        let mcp_path = home.path.with_file_name("mcp.json");
        let broken = "{not valid json";
        fs::write(&mcp_path, broken).unwrap();

        let mut config = home.load();
        assert_eq!(config.patience, 20);
        assert!(config.tool_servers.is_empty());
        assert!(
            config
                .mcp_problem
                .as_deref()
                .is_some_and(|text| text.contains("mcp.json")),
            "mcp_problem should name mcp.json, got: {:?}",
            config.mcp_problem
        );

        // Saving other settings succeeds and does not overwrite the corrupt mcp.json.
        config.patience = 30;
        home.save(&config).unwrap();
        assert_eq!(home.load().patience, 30);
        assert_eq!(fs::read_to_string(&mcp_path).unwrap(), broken);

        // Attempting to save a fresh config without mcp_problem over corrupt mcp.json fails without overwriting it.
        let mut with_tool = config.clone();
        with_tool.mcp_problem = None;
        with_tool.tool_servers.insert(
            "docs".into(),
            ToolServer {
                command: "npx".into(),
                ..ToolServer::default()
            },
        );
        let err = home.save(&with_tool).unwrap_err().to_string();
        assert!(
            err.contains("mcp.json"),
            "error should name mcp.json: {err}"
        );
        assert_eq!(fs::read_to_string(&mcp_path).unwrap(), broken);
    }

    #[test]
    fn mcp_parse_error_log_never_leaks_secret_values() {
        let bad = r#"{"mcpServers": {"docs": {"command": "npx", "env": "TOKEN=sk-secret-value"}}}"#;
        let home = Home::new("no-secret-log", "{}");
        let mcp = mcp_path(&home.path);
        fs::write(&mcp, bad).unwrap();
        let err = mcp_file::read(&mcp).err().unwrap();
        assert!(
            !err.log.contains("sk-secret-value"),
            "log leaked secret: {}",
            err.log
        );
        assert!(
            !err.user.contains("sk-secret-value"),
            "user error leaked secret: {}",
            err.user
        );
    }

    #[test]
    fn runtime_corrupt_mcp_json_keeps_in_memory_servers_on_reload() {
        let home = Home::with_servers("runtime-corrupt", TOOLS);
        let running = home.load();
        assert_eq!(running.tool_servers.len(), 2);

        // Corrupt mcp.json while the app is running.
        let mcp = mcp_path(&home.path);
        fs::write(&mcp, "{broken").unwrap();

        let mut reloaded = home.load();
        reloaded.keep_on_reload(&running);
        assert!(reloaded.mcp_problem.is_some());
        assert_eq!(reloaded.tool_servers.len(), 2);
        assert_eq!(reloaded.tool_servers["files"].env["TOKEN"], "sk-env");

        // Saving another setting keeps both the corrupt mcp.json and the in-memory servers intact.
        reloaded.patience = 28;
        home.save(&reloaded).unwrap();
        assert_eq!(fs::read_to_string(&mcp).unwrap(), "{broken");
    }

    #[test]
    fn plaintext_keys_in_mcp_json_move_to_system_and_stay_on_linux() {
        let home = Home::new("hand-edited-mcp", "{}");
        let mcp = mcp_path(&home.path);
        let raw = r#"{"mcpServers": {"docs": {"command": "npx", "args": ["-y", "docs"], "env": {"API_KEY": "sk-hand"}}}}"#;
        fs::write(&mcp, raw).unwrap();

        // With system keys: secret moves to system and is stripped from mcp.json.
        let loaded = home.load();
        assert_eq!(loaded.tool_servers["docs"].env["API_KEY"], "sk-hand");
        assert!(!home.mcp_text().contains("sk-hand"));
        assert_eq!(home.load().tool_servers["docs"].env["API_KEY"], "sk-hand");

        // Without system keys (Linux): plaintext stays in mcp.json with 0600 permissions.
        let linux = Home::with_servers("linux-mcp", TOOLS);
        let loaded = Config::read(&linux.path, None).unwrap();
        assert_eq!(loaded.tool_servers["files"].env["TOKEN"], "sk-env");
        assert!(linux.mcp_text().contains("sk-env"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(mcp_path(&linux.path))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600);
        }
    }

    #[test]
    fn preserves_unknown_fields_in_mcp_json() {
        let home = Home::new("unknown-fields", "{}");
        let mcp = mcp_path(&home.path);
        let raw = r#"{
            "$schema": "https://example.com/mcp.schema.json",
            "inputs": [{"id": "tok", "type": "promptString"}],
            "mcpServers": {
                "files": {
                    "type": "stdio",
                    "command": "npx",
                    "args": ["-y", "files"],
                    "cwd": "/tmp",
                    "timeout": 30
                }
            }
        }"#;
        fs::write(&mcp, raw).unwrap();

        let mut config = home.load();
        config.patience = 18;
        home.save(&config).unwrap();

        let saved: Value = serde_json::from_str(&home.mcp_text()).unwrap();
        assert_eq!(saved["$schema"], "https://example.com/mcp.schema.json");
        assert_eq!(saved["inputs"][0]["id"], "tok");
        assert_eq!(saved["mcpServers"]["files"]["type"], "stdio");
        assert_eq!(saved["mcpServers"]["files"]["cwd"], "/tmp");
        assert_eq!(saved["mcpServers"]["files"]["timeout"], 30);
    }

    #[test]
    fn mcp_json_accepts_same_formats_as_import() {
        let home = Home::new("import-compat", "{}");
        let mcp = mcp_path(&home.path);

        // disabled: true, serverUrl, httpUrl under mcpServers
        fs::write(
            &mcp,
            r#"{"mcpServers": {
                "off": {"command": "npx", "args": ["x"], "disabled": true},
                "a": {"serverUrl": "https://a.example/mcp"},
                "b": {"httpUrl": "http://127.0.0.1:8080/mcp"}
            }}"#,
        )
        .unwrap();
        let config = home.load();
        assert!(config.mcp_problem.is_none(), "{:?}", config.mcp_problem);
        assert!(!config.tool_servers["off"].enabled);
        assert_eq!(config.tool_servers["a"].url, "https://a.example/mcp");
        assert_eq!(config.tool_servers["b"].url, "http://127.0.0.1:8080/mcp");

        // servers wrapper
        fs::write(&mcp, r#"{"servers": {"one": {"command": "npx"}}}"#).unwrap();
        let config = home.load();
        assert!(config.mcp_problem.is_none(), "{:?}", config.mcp_problem);
        assert!(config.tool_servers.contains_key("one"));

        // bare top-level object
        fs::write(&mcp, r#"{"bare": {"command": "npx"}}"#).unwrap();
        let config = home.load();
        assert!(config.mcp_problem.is_none(), "{:?}", config.mcp_problem);
        assert!(config.tool_servers.contains_key("bare"));
    }

    #[test]
    fn repaired_mcp_json_is_not_overwritten_by_stale_broken_config() {
        let home = Home::new("repaired-mcp", OLD);
        let mcp = mcp_path(&home.path);
        fs::write(&mcp, "{broken").unwrap();

        let mut stale = home.load();
        assert!(stale.mcp_problem.is_some());

        // User repairs mcp.json externally while stale Config is still in memory.
        let repaired = r#"{"mcpServers": {"docs": {"command": "npx", "args": ["-y", "docs"]}}}"#;
        fs::write(&mcp, repaired).unwrap();

        // Saving other settings with the stale Config must NOT overwrite repaired mcp.json with empty servers.
        stale.patience = 40;
        home.save(&stale).unwrap();
        assert!(
            home.load().tool_servers.contains_key("docs"),
            "repaired mcp.json was overwritten: {}",
            home.mcp_text()
        );
    }

    #[cfg(unix)]
    #[test]
    fn unix_tightens_hand_written_mcp_json_permissions_to_600() {
        use std::os::unix::fs::PermissionsExt;

        let home = Home::new("perm-644", "{}");
        let mcp = mcp_path(&home.path);
        fs::write(&mcp, r#"{"mcpServers": {"docs": {"command": "npx"}}}"#).unwrap();
        fs::set_permissions(&mcp, fs::Permissions::from_mode(0o644)).unwrap();

        let _ = Config::read(&home.path, None).unwrap();
        let mode = fs::metadata(&mcp).unwrap().permissions().mode() & 0o777;
        assert_eq!(
            mode, 0o600,
            "hand-written mcp.json should be tightened to 0600"
        );
    }

    #[test]
    fn bare_mcp_json_stays_valid_after_removing_last_server() {
        let home = Home::new("bare-empty", "{}");
        let mcp = mcp_path(&home.path);
        fs::write(&mcp, r#"{"one": {"command": "npx"}}"#).unwrap();

        let mut config = home.load();
        assert!(config.mcp_problem.is_none());
        config.tool_servers.clear();
        home.save(&config).unwrap();

        let reloaded = home.load();
        assert!(
            reloaded.mcp_problem.is_none(),
            "deleting the last server from bare mcp.json must not make it unreadable: {:?}\n{}",
            reloaded.mcp_problem,
            home.mcp_text()
        );
        assert!(reloaded.tool_servers.is_empty());
    }

    #[test]
    fn tasks_only_begin_with_the_providers_that_chat_uses() {
        let mut config = Config::default();
        config.providers.get_mut("claude").unwrap().api_key = "a".into();
        config.follow_chat(false);
        let names = |config: &Config| {
            let line = config.task_line().into_iter();
            line.map(|provider| provider.model).collect::<Vec<_>>()
        };
        let claude = config.providers["claude"].model.clone();
        assert_eq!(names(&config), std::slice::from_ref(&claude));

        // Set up for the chat later, so the user has not chosen them for tasks.
        config.providers.get_mut("openai").unwrap().api_key = "b".into();
        let custom = config.providers.get_mut("custom").unwrap();
        custom.base_url = "http://localhost:11434/v1".into();
        custom.model = "mine".into();
        assert_eq!(names(&config), std::slice::from_ref(&claude));
        config.turn_task_provider("custom", true);
        assert_eq!(names(&config), [claude, "mine".into()]);

        // An earlier version has saved it without a model.
        let old = r#"{"providers": {"custom": {"base_url": "http://localhost:1/v1", "model": "mine"}},
            "task_models": {"follow": false, "order": [], "enabled": ["custom"], "models": {"custom": ""}}}"#;
        assert_eq!(names(&read(old)), ["mine"]);
    }

    #[test]
    fn task_models_may_lack_fields_in_the_file() {
        let read = |tasks: &str| {
            let file = format!(r#"{{"task_models": {tasks}}}"#);
            serde_json::from_str::<FileConfig>(&file).map(FileConfig::into_config)
        };
        assert!(read("{}").unwrap().follows_chat());
        let mut config = read(r#"{"follow": false, "enabled": ["claude"]}"#).unwrap();
        config.providers.get_mut("claude").unwrap().api_key = "a".into();
        assert_eq!(config.task_line()[0].name, "Claude");
    }

    #[test]
    fn reads_files_that_begin_with_a_byte_order_mark() {
        let home = Home::new("bom", "\u{feff}{\"patience\": 20}");
        let mcp = "\u{feff}{\"mcpServers\": {\"files\": {\"command\": \"npx\"}}}";
        fs::write(mcp_path(&home.path), mcp).unwrap();
        let config = Config::read(&home.path, Some(&home.memory)).unwrap();
        assert_eq!((config.patience, config.mcp_problem.clone()), (20, None));
        assert!(config.tool_servers.contains_key("files"));
    }

    #[test]
    fn spaces_around_an_address_or_for_a_key_do_not_lose_the_key() {
        let mut config = Config::default();
        config.providers.get_mut("claude").unwrap().api_key = "sk-old".into();
        let url = config.providers["claude"].base_url.clone();
        for (url, key) in [(format!(" {url} "), ""), (url, "  ")] {
            let mut new = config.clone();
            let claude = new.providers.get_mut("claude").unwrap();
            (claude.base_url, claude.api_key) = (url, key.into());
            config.update(new);
            assert_eq!(config.providers["claude"].api_key, "sk-old");
        }
    }

    #[test]
    fn a_key_that_comes_back_wrong_does_not_replace_the_old_one() {
        let home = Home::new("garbled", OLD);
        home.load();
        let before = home.memory.entries.borrow().clone();
        fs::write(&home.path, OLD.replace("sk-old", "sk-new")).unwrap();
        home.memory.garbles.set(true);
        assert_eq!(home.key("deepseek"), "sk-new");
        assert!(home.text().contains("sk-new"));
        assert!(*home.memory.entries.borrow() == before);
    }

    #[test]
    fn servers_can_have_the_names_of_the_wrappers() {
        for name in ["servers", "mcpServers"] {
            let home = Home::new(&format!("reserved-{name}"), "{}");
            fs::write(mcp_path(&home.path), r#"{"one": {"command": "npx"}}"#).unwrap();
            let mut config = home.load();
            let one = config.tool_servers["one"].clone();
            config.tool_servers.insert(name.into(), one);
            home.save(&config).unwrap();
            let saved = home.load();
            assert_eq!(saved.mcp_problem, None);
            assert!(
                saved
                    .tool_servers
                    .keys()
                    .eq(["one", name].iter().collect::<BTreeSet<_>>())
            );
        }
    }

    #[test]
    fn a_server_needs_an_address_with_a_host() {
        for (url, good) in [
            ("https://", false),
            ("https:///mcp", false),
            ("https://x/mcp", true),
        ] {
            let text = format!(r#"{{"mcpServers": {{"a": {{"url": "{url}"}}}}}}"#);
            assert_eq!(parse_mcp_servers(&text).is_ok(), good, "{url}");
        }

        // One that is in the file already does not take the others along.
        let home = Home::new("bad-address", "{}");
        let text = r#"{"mcpServers": {"good": {"command": "npx"}, "bad": {"url": "https://"}}}"#;
        fs::write(mcp_path(&home.path), text).unwrap();
        let config = home.load();
        assert_eq!((config.tool_servers.len(), config.mcp_problem), (2, None));
    }

    #[test]
    fn tasks_keep_the_providers_whose_keys_cannot_be_read_now() {
        let home = Home::new("unread-tasks", OLD);
        home.load();
        home.memory.locked.set(true);
        let mut config = home.load();
        config.follow_chat(false);
        config.providers.get_mut("proxy").unwrap().api_key = "sk-proxy".into();
        assert_eq!(config.task_line().len(), 1);
    }

    #[test]
    fn remember_chat_defaults_on_persists_and_survives_page_update() {
        let home = Home::new("remember-chat", "{}");
        let mut config = home.load();
        assert!(config.remember_chat);

        config.remember_chat = false;
        config.write(&home.path, Some(&home.memory)).unwrap();
        let mut reloaded = home.load();
        assert!(!reloaded.remember_chat);

        // Updating other page settings must not overwrite remember_chat.
        reloaded.update(Config {
            patience: 25,
            ..Config::default()
        });
        assert!(!reloaded.remember_chat);
        assert_eq!(reloaded.patience, 25);
    }

    #[test]
    fn mute_hotkey_defaults_persists_empty_and_custom_and_survives_page_update() {
        let home = Home::new("mute-hotkey", "{}");
        let mut config = home.load();
        assert_eq!(config.mute_hotkey, "Ctrl+Alt+M");

        config.mute_hotkey.clear();
        config.write(&home.path, Some(&home.memory)).unwrap();
        let mut reloaded = home.load();
        assert_eq!(reloaded.mute_hotkey, "");

        reloaded.mute_hotkey = "Ctrl+Shift+F9".into();
        reloaded.write(&home.path, Some(&home.memory)).unwrap();
        let mut custom = home.load();
        assert_eq!(custom.mute_hotkey, "Ctrl+Shift+F9");

        custom.update(Config {
            patience: 20,
            ..Config::default()
        });
        assert_eq!(custom.mute_hotkey, "Ctrl+Shift+F9");
    }

    #[test]
    fn nexus_is_off_at_first_and_survives_page_update() {
        let home = Home::new("nexus", "{}");
        let mut config = home.load();
        assert!(!config.nexus);
        assert_eq!(config.nexus_at, "http://127.0.0.1:5799");

        config.nexus = true;
        config.nexus_at = "http://mac:5688".into();
        config.write(&home.path, Some(&home.memory)).unwrap();
        let mut reloaded = home.load();
        reloaded.update(Config::default());
        assert!(reloaded.nexus);
        assert_eq!(reloaded.nexus_at, "http://mac:5688");
    }

    #[test]
    fn the_token_of_the_hub_is_only_in_the_system() {
        let home = Home::new("hub", "{}");
        let mut config = home.load();
        assert!(!config.hub.is_paired());
        home.save(&config).unwrap();
        assert!(!home.text().contains("hub"));

        let hub = Hub {
            on: true,
            url: "wss://hub.example/ws".into(),
            name: "pc".into(),
            token: "m6_secret".into(),
        };
        config.pair(hub.clone());
        home.save(&config).unwrap();
        assert!(!home.text().contains("m6_secret"));
        assert!(!format!("{:?}", home.load()).contains("m6_secret"));
        let mut again = home.load();
        again.update(Config::default());
        assert_eq!(again.hub, hub);

        // Another hub does not get it.
        let other = home.text().replace("hub.example", "other.example");
        fs::write(&home.path, other).unwrap();
        assert_eq!(home.load().hub.token, "");

        // One that the system does not take is an error, and not in the file.
        let token = "m6_longer-than-the-system-allows".to_string();
        config.pair(Hub { token, ..hub });
        assert!(home.save(&config).is_err());
        assert!(!home.text().contains("m6_"));

        config.pair(Hub::default());
        home.save(&config).unwrap();
        assert!(!home.load().hub.is_paired());
    }

    #[test]
    fn old_helper_order_separates_the_worker_from_its_engine() {
        let round_trip = |config: &Config| serde_json::from_str::<Value>(&written(config)).unwrap();
        for (first, on, claude) in [
            ("claude-code", true, true),
            ("claude-code", false, false),
            ("builtin", true, false),
        ] {
            let last = if first == "builtin" {
                "claude-code"
            } else {
                "builtin"
            };
            let config=read(&json!({"helpers":[
                {"id":"a","on":true},{"id":first,"on":on},{"id":"b","on":true},{"id":last,"on":true}
            ]}).to_string());
            let disk = round_trip(&config);
            assert_eq!(disk["helpers"][1]["id"], "sixer:worker");
            assert_eq!(disk["helpers"][1]["on"], true);
            assert_eq!(disk["helpers"][2]["id"], "b");
            assert_eq!(disk["helpers"].as_array().unwrap().len(), 3);
            assert_eq!(disk["worker_claude"].as_bool().unwrap_or_default(), claude);
            assert_eq!(round_trip(&read(&disk.to_string())), disk);
        }
        let renamed =
            read(r#"{"helpers":[{"id":"a","on":true},{"id":"mr-six:worker","on":false}]}"#);
        let helpers = round_trip(&renamed)["helpers"].clone();
        assert_eq!(
            helpers,
            json!([{"id":"a","on":true},{"id":"sixer:worker","on":false}])
        );
        let alone = read(r#"{"helpers":[{"id":"claude-code","on":true}]}"#);
        assert!(!alone.worker_claude);
        let disabled = json!({"helpers":[{"id":"sixer:worker","on":false}],"worker_claude":true});
        assert_eq!(round_trip(&read(&disabled.to_string())), disabled);
    }

    #[test]
    fn the_helpers_stay_when_a_page_is_saved_and_old_projects_go() {
        let old = json!({"projects": [{"name": "a", "folder": "/a"}]});
        let home = Home::new("helpers", &old.to_string());
        let mut config = home.load();
        assert!(config.helpers.is_empty());
        config.helpers = vec![HelperChoice {
            id: "one".into(),
            name: "一号".into(),
            on: true,
        }];
        config.write(&home.path, Some(&home.memory)).unwrap();
        assert!(!fs::read_to_string(&home.path).unwrap().contains("projects"));
        let mut reloaded = home.load();
        reloaded.update(Config::default());
        assert_eq!(reloaded.helpers, config.helpers);
    }
}
