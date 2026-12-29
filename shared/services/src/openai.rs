//! <https://developers.openai.com/api/reference/resources/chat/subresources/completions/methods/create>

use crate::{Preset, Service, Setup, Switch, Thinking};
use serde_json::{Value, json};

pub struct OpenAi;

impl Service for OpenAi {
    fn preset(&self) -> Option<Preset> {
        Some(Preset {
            key: "openai",
            name: "ChatGPT",
            address: "https://api.openai.com/v1",
            model: "gpt-6-luna",
            key_page: Some("https://platform.openai.com/api-keys"),
        })
    }

    fn serves(&self, address: &str) -> bool {
        address.trim_end_matches('/') == "https://api.openai.com/v1"
    }

    fn with_plan(&self) -> Option<&'static dyn Service> {
        Some(&crate::chatgpt::ChatGpt)
    }

    fn thinking(&self, setup: &Setup) -> Thinking {
        // With the chat completions API, these take tools only with the effort "none".
        let chat_only = setup.is_one_of(&["gpt-6-luna", "gpt-6-sol"]);
        let others = [
            "gpt-5.1",
            "gpt-5.2",
            "gpt-5.4",
            "gpt-5.4-mini",
            "gpt-5.4-nano",
            "gpt-5.5",
        ];
        if !chat_only && !setup.is_one_of(&others) {
            return Thinking::default();
        }
        let by_fields = || {
            let effort = setup.text("/reasoning_effort");
            effort.is_some_and(|effort| effort != "none")
        };
        Thinking {
            switch: Switch::Works,
            on: setup.thinking.unwrap_or_else(by_fields),
            chat_only,
        }
    }

    fn fields(&self, setup: &Setup) -> Value {
        let thinking = self.thinking(setup);
        if !thinking.switch.offered() {
            return setup.without("reasoning_effort", "/reasoning_effort", "none");
        }
        let mut fields = setup.map();
        if !thinking.on {
            fields.insert("reasoning_effort".into(), json!("none"));
            return fields.into();
        }
        for key in ["temperature", "top_p", "logprobs", "top_logprobs"] {
            fields.remove(key);
        }
        let effort = fields.get("reasoning_effort");
        if effort.is_none_or(|effort| effort == "none") {
            fields.insert("reasoning_effort".into(), json!("low"));
        }
        fields.into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fields(model: &str, extra: Value, thinking: Option<bool>) -> Value {
        OpenAi.fields(&Setup {
            model,
            extra: &extra,
            thinking,
        })
    }

    #[test]
    fn preserves_manual_effort_for_models_without_a_switch() {
        let extra = json!({"reasoning_effort":"high"});
        assert_eq!(fields("gpt-5", extra.clone(), None), extra);
    }

    #[test]
    fn incompatible_sampling_controls_return_after_thinking_is_disabled() {
        let extra =
            json!({"temperature":0.3,"top_p":0.5,"logprobs":true,"top_logprobs":2,"seed":7});
        assert_eq!(
            fields("gpt-5.4", extra.clone(), Some(true)),
            json!({"reasoning_effort":"low","seed":7})
        );
        assert_eq!(fields("gpt-5.4", extra, Some(false))["temperature"], 0.3);
    }
}
