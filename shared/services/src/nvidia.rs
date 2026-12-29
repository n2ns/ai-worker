//! The models that NVIDIA hosts, at <https://build.nvidia.com>.

use crate::{Preset, Service, Setup, Switch, Thinking};
use serde_json::{Value, json};

pub struct Nvidia;

impl Service for Nvidia {
    fn preset(&self) -> Option<Preset> {
        Some(Preset {
            key: "nvidia",
            name: "NVIDIA",
            address: "https://integrate.api.nvidia.com/v1",
            model: "nvidia/nemotron-3.5-super-vl-120b-a12b",
            key_page: Some("https://build.nvidia.com/settings/api-keys"),
        })
    }

    fn serves(&self, address: &str) -> bool {
        address.trim_end_matches('/') == "https://integrate.api.nvidia.com/v1"
    }

    /// Tried with these models on 2026-12-27.
    fn thinking(&self, setup: &Setup) -> Thinking {
        let known = ["nvidia/nemotron-3", "qwen/"];
        if !known.iter().any(|name| setup.model.starts_with(name)) {
            return Thinking::default();
        }
        let by_fields = || {
            let on = setup.extra.pointer("/chat_template_kwargs/enable_thinking");
            on.is_some_and(|on| on == true)
        };
        Thinking {
            switch: Switch::Works,
            on: setup.thinking.unwrap_or_else(by_fields),
            chat_only: false,
        }
    }

    fn fields(&self, setup: &Setup) -> Value {
        let thinking = self.thinking(setup);
        if !thinking.switch.offered() {
            return setup.extra.clone();
        }
        let mut fields = setup.map();
        let options = fields.entry("chat_template_kwargs");
        if let Some(options) = options.or_insert_with(|| json!({})).as_object_mut() {
            options.insert("enable_thinking".into(), json!(thinking.on));
        }
        fields.into()
    }
}
