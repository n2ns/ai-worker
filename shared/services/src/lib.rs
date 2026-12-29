//! What is special about each service with cloud models. Everything about one of them is in its own
//! file. Nothing here uses the network: this only says what to send, and what an answer means.

mod anthropic;
pub mod chatgpt;
mod cloudflare;
mod deepseek;
mod generic;
mod nvidia;
mod openai;

use serde_json::{Map, Value};
use std::time::Duration;

/// All that have something special, in the order before the user changes it.
const KNOWN: [&dyn Service; 5] = [
    &deepseek::DeepSeek,
    &openai::OpenAi,
    &anthropic::Anthropic,
    &nvidia::Nvidia,
    &cloudflare::Cloudflare,
];

/// The service at this address.
pub fn of(address: &str) -> &'static dyn Service {
    let mut known = KNOWN.into_iter();
    known
        .find(|service| service.serves(address))
        .unwrap_or(&generic::Generic)
}

/// What the settings begin with, in the order before the user changes it.
pub fn presets() -> impl Iterator<Item = Preset> {
    let all = KNOWN.into_iter().chain([&generic::Generic as &dyn Service]);
    all.filter_map(Service::preset)
}

/// How a service wants to be asked, and how it answers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Protocol {
    /// The chat completions API of OpenAI, which most of them offer.
    Chat,
    /// The newer one of OpenAI.
    Responses,
}

/// A service with the chat completions API of OpenAI, as far as nothing else is said here.
pub trait Service: Send + Sync {
    /// How the settings offer it, if they do.
    fn preset(&self) -> Option<Preset> {
        None
    }

    fn serves(&self, address: &str) -> bool;

    /// The same service when the plan of an account pays instead of a key, if it has that.
    fn with_plan(&self) -> Option<&'static dyn Service> {
        None
    }

    fn protocol(&self) -> Protocol {
        Protocol::Chat
    }

    fn thinking(&self, _: &Setup) -> Thinking {
        Thinking::default()
    }

    /// The fields to add to a request: those of the user, changed so that the model thinks or not and
    /// accepts them.
    fn fields(&self, setup: &Setup) -> Value {
        setup.extra.clone()
    }

    /// The same request without an option that the service may refuse with the status 400, if there is
    /// one in it.
    fn milder(&self, _: &Setup, _request: &Value) -> Option<Value> {
        None
    }

    /// Whether the answer to this request may tell how the model judges it before it calls a tool,
    /// as if that was for the user.
    fn thinks_aloud(&self, _request: &Value) -> bool {
        false
    }

    /// How to ask for the names of the models.
    fn models(&self, address: &str, key: &str) -> Query {
        let bearer = || ("authorization", format!("Bearer {key}"));
        Query {
            url: format!("{}/models", address.trim_end_matches('/')),
            headers: (!key.is_empty()).then(bearer).into_iter().collect(),
        }
    }

    /// The names of the models in the answer to [`Service::models`], or nothing if it has none.
    fn names(&self, answer: &Value) -> Option<Vec<String>> {
        let models = answer["data"].as_array()?.iter();
        let names = models.filter_map(|model| model["id"].as_str());
        let mut names: Vec<_> = names.map(String::from).collect();
        names.sort();
        Some(names)
    }

    /// What an answer with an error status says, or nothing if it is not in the form of this service.
    fn refusal(&self, _status: u16, body: &str) -> Option<Refusal> {
        let body: Value = serde_json::from_str(body).ok()?;
        Some(Refusal {
            message: body["error"]["message"].as_str()?.into(),
            wait: None,
        })
    }
}

pub struct Preset {
    /// Its name in the settings file, which never changes.
    pub key: &'static str,
    /// Its name for the user.
    pub name: &'static str,
    pub address: &'static str,
    pub model: &'static str,
    /// The official page where the user gets a key.
    pub key_page: Option<&'static str>,
}

/// What the user has set for a model.
pub struct Setup<'a> {
    pub model: &'a str,
    /// More fields for each request.
    pub extra: &'a Value,
    /// Whether it should think. Without a choice, the fields decide.
    pub thinking: Option<bool>,
}

impl Setup<'_> {
    fn text(&self, pointer: &str) -> Option<&str> {
        self.extra.pointer(pointer)?.as_str()
    }

    /// Whether it is this model, or a version of it with a date.
    fn is(&self, name: &str) -> bool {
        let Some(rest) = self.model.strip_prefix(name) else {
            return false;
        };
        rest.is_empty()
            || rest.strip_prefix('-').is_some_and(|date| {
                matches!(date.len(), 8 | 10) && date.chars().all(|c| c.is_ascii_digit() || c == '-')
            })
    }

    fn is_one_of(&self, names: &[&str]) -> bool {
        names.iter().any(|name| self.is(name))
    }

    /// The fields of the user, to be changed.
    fn map(&self) -> Map<String, Value> {
        self.extra.as_object().cloned().unwrap_or_default()
    }

    /// The fields of the user without this one if it has this value.
    fn without(&self, name: &str, pointer: &str, value: &str) -> Value {
        let mut extra = self.extra.clone();
        if self.text(pointer) == Some(value)
            && let Some(fields) = extra.as_object_mut()
        {
            fields.remove(name);
        }
        extra
    }
}

/// Whether the user can choose that the model thinks.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Switch {
    Works,
    /// The service may ignore or refuse that it should not think.
    MayBeIgnored,
    AlwaysOn,
    /// The limit that the user has set for the answer is too short to think.
    NoRoom,
    #[default]
    Unknown,
}

impl Switch {
    pub fn offered(self) -> bool {
        matches!(self, Self::Works | Self::MayBeIgnored)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Thinking {
    pub switch: Switch,
    /// As far as it is known.
    pub on: bool,
    /// It cannot use tools while it thinks.
    pub chat_only: bool,
}

/// A request without a body.
pub struct Query {
    pub url: String,
    pub headers: Vec<(&'static str, String)>,
}

pub struct Refusal {
    pub message: String,
    /// The service does not answer before this time is over.
    pub wait: Option<Duration>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_preset_belongs_to_its_service() {
        let keys: Vec<_> = presets().map(|preset| preset.key).collect();
        assert_eq!(keys, ["deepseek", "openai", "claude", "nvidia", "custom"]);
        for service in KNOWN {
            if let Some(preset) = service.preset() {
                let same = of(preset.address).preset().unwrap();
                assert_eq!(same.key, preset.key);
            }
        }
        assert_eq!(of("https://proxy.example").preset().unwrap().key, "custom");
    }
}
