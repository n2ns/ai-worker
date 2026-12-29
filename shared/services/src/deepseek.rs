//! <https://api-docs.deepseek.com/guides/thinking_mode>

use crate::{Preset, Service, Setup, Switch, Thinking};
use serde_json::{Value, json};

pub struct DeepSeek;

impl Service for DeepSeek {
    fn preset(&self) -> Option<Preset> {
        Some(Preset {
            key: "deepseek",
            name: "DeepSeek",
            address: "https://api.deepseek.com",
            model: "deepseek-flash",
            key_page: Some("https://platform.deepseek.com/api_keys"),
        })
    }

    fn serves(&self, address: &str) -> bool {
        matches!(
            address.trim_end_matches('/'),
            "https://api.deepseek.com" | "https://api.deepseek.com/v1"
        )
    }

    fn thinking(&self, setup: &Setup) -> Thinking {
        let models = [
            "deepseek-flash",
            "deepseek-v4-flash",
            "deepseek-v4-flash-vision-exp",
            "deepseek-v4-pro",
        ];
        if !models.contains(&setup.model) {
            return Thinking::default();
        }
        let by_fields = || match setup.text("/thinking/type") {
            Some(kind) => kind == "enabled",
            None => setup
                .text("/reasoning_effort")
                .is_some_and(|effort| effort != "none"),
        };
        Thinking {
            switch: Switch::Works,
            on: setup.thinking.unwrap_or_else(by_fields),
            // It wants its thoughts back with the results, and the history does not have them.
            chat_only: true,
        }
    }

    fn fields(&self, setup: &Setup) -> Value {
        let thinking = self.thinking(setup);
        if !thinking.switch.offered() {
            return setup.without("thinking", "/thinking/type", "disabled");
        }
        let mut fields = setup.map();
        let kind = if thinking.on { "enabled" } else { "disabled" };
        fields.insert("thinking".into(), json!({"type": kind}));
        fields.into()
    }
}
