//! Claude through the API that is compatible with the one of OpenAI:
//! <https://platform.claude.com/docs/en/cli-sdks-libraries/libraries/openai-sdk>

use crate::{Preset, Query, Service, Setup, Switch, Thinking};
use serde_json::{Value, json};

pub struct Anthropic;

/// The smallest number of tokens to think with.
const BUDGET: u64 = 1024;

impl Anthropic {
    fn switch(setup: &Setup) -> Switch {
        let number = |pointer| setup.extra.pointer(pointer).and_then(Value::as_u64);
        // <https://platform.claude.com/docs/en/build-with-claude/thinking/turn-off>
        if setup.is_one_of(&["claude-haiku-5-5", "claude-opus-5"]) {
            return match setup.text("/output_config/effort") {
                None | Some("low" | "medium" | "high") => Switch::MayBeIgnored,
                _ => Switch::AlwaysOn,
            };
        }
        if setup.is_one_of(&[
            "claude-sonnet-4-6",
            "claude-opus-4-6",
            "claude-haiku-4-5",
            "claude-sonnet-4-5",
            "claude-opus-4-5",
        ]) {
            let budget = number("/thinking/budget_tokens")
                .unwrap_or(BUDGET)
                .max(BUDGET);
            let limits = ["/max_tokens", "/max_completion_tokens"].map(number);
            let short = limits.into_iter().flatten().any(|limit| limit <= budget);
            return if short { Switch::NoRoom } else { Switch::Works };
        }
        let always = ["claude-sonnet-5", "claude-opus-5", "claude-fable-5"];
        if always.iter().any(|name| setup.model.starts_with(name)) {
            Switch::AlwaysOn
        } else {
            Switch::Unknown
        }
    }
}

impl Service for Anthropic {
    fn preset(&self) -> Option<Preset> {
        Some(Preset {
            key: "claude",
            name: "Claude",
            address: "https://api.anthropic.com/v1",
            model: "claude-haiku-5-5",
            key_page: Some("https://platform.claude.com/settings/keys"),
        })
    }

    fn serves(&self, address: &str) -> bool {
        address.trim_end_matches('/') == "https://api.anthropic.com/v1"
    }

    fn thinking(&self, setup: &Setup) -> Thinking {
        let switch = Self::switch(setup);
        // This one writes its thoughts into the answer if it cannot think, see `thinks_aloud`.
        let by_fields = || match setup.text("/thinking/type") {
            Some(kind) => kind == "enabled",
            None => setup.is("claude-haiku-5-5"),
        };
        Thinking {
            switch,
            on: match switch {
                Switch::AlwaysOn => true,
                Switch::Works | Switch::MayBeIgnored => setup.thinking.unwrap_or_else(by_fields),
                Switch::NoRoom | Switch::Unknown => false,
            },
            chat_only: false,
        }
    }

    fn fields(&self, setup: &Setup) -> Value {
        let Thinking { switch, on, .. } = self.thinking(setup);
        if switch == Switch::Unknown {
            return setup.without("thinking", "/thinking/type", "disabled");
        }
        if !switch.offered() && !setup.extra.is_object() {
            return setup.extra.clone();
        }
        let mut fields = setup.map();
        let thinking = fields.remove("thinking");
        let thinking = match switch {
            Switch::MayBeIgnored if !on => Some(json!({"type": "disabled"})),
            Switch::Works if on => {
                let usable = |thinking: &Value| {
                    let budget = thinking["budget_tokens"].as_u64();
                    thinking["type"] == "enabled" && budget.is_some_and(|budget| budget >= BUDGET)
                };
                let new = || json!({"type": "enabled", "budget_tokens": BUDGET});
                Some(thinking.filter(usable).unwrap_or_else(new))
            }
            _ => None,
        };
        fields.extend(thinking.map(|thinking| ("thinking".into(), thinking)));
        fields.into()
    }

    /// Only the native API is documented to accept that the model should not think.
    fn milder(&self, setup: &Setup, request: &Value) -> Option<Value> {
        let refusable = Self::switch(setup) == Switch::MayBeIgnored
            && request["thinking"]["type"] == "disabled";
        refusable.then(|| {
            let mut request = request.clone();
            request.as_object_mut().unwrap().remove("thinking");
            request
        })
    }

    /// Without thinking, these models write it into the answer, whatever they are told:
    /// <https://platform.claude.com/docs/en/build-with-claude/prompt-engineering/prompting-claude-haiku-5-5#keep-reasoning-out-of-user-facing-text>
    fn thinks_aloud(&self, request: &Value) -> bool {
        request["thinking"]["type"] == "disabled"
    }

    /// Only the chat completions take the key like those of the others.
    fn models(&self, address: &str, key: &str) -> Query {
        Query {
            url: format!("{}/models?limit=1000", address.trim_end_matches('/')),
            headers: vec![
                ("anthropic-version", "2023-06-01".into()),
                ("x-api-key", key.into()),
            ],
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn setup<'a>(model: &'a str, extra: &'a Value, thinking: Option<bool>) -> Setup<'a> {
        Setup {
            model,
            extra,
            thinking,
        }
    }

    #[test]
    fn changing_models_does_not_send_incompatible_thinking_fields() {
        let extra = json!({"temperature":0.2,"thinking":{"type":"disabled"}});
        for model in [
            "claude-opus-5-5",
            "claude-opus-5-6",
            "claude-sonnet-5-5",
            "claude-sonnet-5-6",
            "claude-fable-5",
            "claude-sonnet-5-6-20261202",
        ] {
            let setup = setup(model, &extra, None);
            assert_eq!(Anthropic.thinking(&setup).switch, Switch::AlwaysOn);
            assert_eq!(Anthropic.fields(&setup), json!({"temperature":0.2}));
        }
        let extra = json!({"output_config":{"effort":"max"},"thinking":{"type":"disabled"}});
        let haiku = setup("claude-haiku-5-5", &extra, None);
        assert_eq!(Anthropic.thinking(&haiku).switch, Switch::AlwaysOn);
        assert!(Anthropic.fields(&haiku).get("thinking").is_none());
        let none = json!({});
        let sonnet = |thinking| Anthropic.fields(&setup("claude-sonnet-4-6", &none, thinking));
        assert!(sonnet(None).get("thinking").is_none());
        assert_eq!(
            sonnet(Some(true))["thinking"],
            json!({"type":"enabled","budget_tokens":1024})
        );
    }

    #[test]
    fn haiku_thinks_unless_the_user_says_no() {
        let (none, off) = (json!({}), json!({"thinking":{"type":"disabled"}}));
        let thinks = |extra, thinking| {
            let setup = setup("claude-haiku-5-5-20261201", extra, thinking);
            let fields = Anthropic.fields(&setup);
            assert_eq!(
                Anthropic.thinks_aloud(&fields),
                !Anthropic.thinking(&setup).on
            );
            Anthropic.thinking(&setup).on
        };
        assert!(thinks(&none, None));
        assert!(!thinks(&none, Some(false)) && !thinks(&off, None));
        assert!(!Anthropic.thinking(&setup("claude-opus-5", &none, None)).on);
    }

    #[test]
    fn an_existing_output_limit_must_leave_room_for_thinking() {
        for field in ["max_tokens", "max_completion_tokens"] {
            let extra = json!({field:512});
            let setup = setup("claude-sonnet-4-6", &extra, Some(true));
            assert_eq!(Anthropic.fields(&setup), extra);
            assert!(!Anthropic.thinking(&setup).switch.offered());
        }
    }

    #[test]
    fn asks_for_the_models_with_a_key_of_its_own_kind() {
        let query = Anthropic.models("https://api.anthropic.com/v1/", "k");
        assert_eq!(query.url, "https://api.anthropic.com/v1/models?limit=1000");
        assert!(query.headers.contains(&("x-api-key", "k".into())));
    }
}
