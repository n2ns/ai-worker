//! An address that belongs to none of the others, such as a program on this computer or a gateway.

use crate::{KNOWN, Preset, Refusal, Service};

pub struct Generic;

impl Service for Generic {
    fn preset(&self) -> Option<Preset> {
        Some(Preset {
            key: "custom",
            name: "自定义",
            address: "http://localhost:11434/v1",
            model: "",
            key_page: None,
        })
    }

    fn serves(&self, _: &str) -> bool {
        true
    }

    /// A gateway passes on the errors of the service behind it.
    fn refusal(&self, status: u16, body: &str) -> Option<Refusal> {
        let all = KNOWN.iter();
        all.filter_map(|service| service.refusal(status, body))
            .max_by_key(|refusal| refusal.wait)
    }
}
