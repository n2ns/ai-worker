//! A server with tools, which speaks the Model Context Protocol (MCP).

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;

/// Either a program on this computer or an address. The names of the fields are those that other
/// programs use for it, too. The settings file has the names in `env` and `headers` without the
/// values, and the address up to its `?`. The system keeps the rest like the API keys.
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(default)]
pub struct ToolServer {
    #[serde(skip_serializing_if = "is_true")]
    pub enabled: bool,
    /// The program, which talks through its standard input and output. Empty for an address.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub command: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,
    /// More environment variables for the program. The values can be secret.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    /// The address of a server that is running already. What follows a `?` can be secret.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub url: String,
    /// More headers for each request to the address. The values can be secret.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub headers: BTreeMap<String, String>,
    /// Unknown fields written by the user or another program, preserved on save.
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

fn is_true(value: &bool) -> bool {
    *value
}

impl Default for ToolServer {
    fn default() -> Self {
        Self {
            enabled: true,
            command: String::new(),
            args: Vec::new(),
            env: BTreeMap::new(),
            url: String::new(),
            headers: BTreeMap::new(),
            extra: BTreeMap::new(),
        }
    }
}

impl ToolServer {
    /// Look at everything that can be secret, or change it. `look` gets a unique name without any
    /// secret, the entry of the system, and the value. The entry has the program or the address, so
    /// that no other one gets the value.
    pub(crate) fn each_secret(
        &mut self,
        name: &str,
        look: &mut impl FnMut(&str, String, &mut String),
    ) {
        let (address, query) = match self.url.split_once('?') {
            Some((address, query)) => (address.to_string(), Some(query.to_string())),
            None => (self.url.clone(), None),
        };
        let mut own = vec![name, &self.command, &address];
        own.extend(self.args.iter().map(String::as_str));
        let entry = |what: &str| {
            let hash = fingerprint(own.iter().copied().chain([what]));
            format!("tool {name} {}{address} {what} {hash}", self.command)
        };
        for (key, value) in &mut self.env {
            let what = format!("env {key}");
            look(&format!("tool {name} {what}"), entry(&what), value);
        }
        for (key, value) in &mut self.headers {
            let what = format!("header {key}");
            look(&format!("tool {name} {what}"), entry(&what), value);
        }
        if let Some(mut query) = query {
            look(&format!("tool {name} ?"), entry("?"), &mut query);
            // The mark stays, so that the rest is looked for the next time.
            self.url = format!("{address}?{query}");
        }
    }

    pub(crate) fn tidy(&mut self) {
        self.command = self.command.trim().into();
        self.url = self.url.trim().into();
    }
}

/// Tells entries apart that differ only in the arguments, which can be long or private, or in the case
/// of their letters, which some systems ignore. With npx and others, only the arguments say what really
/// starts.
pub(crate) fn fingerprint<'a>(parts: impl Iterator<Item = &'a str>) -> String {
    let mut hash = Sha256::new();
    for part in parts {
        hash.update((part.len() as u64).to_le_bytes());
        hash.update(part);
    }
    let hash = hash.finalize();
    hash[..8].iter().map(|byte| format!("{byte:02x}")).collect()
}

#[test]
fn another_case_is_another_entry() {
    let entry = |url: &str, key: &str| {
        let mut server = ToolServer {
            url: url.into(),
            headers: [(key.to_string(), String::new())].into(),
            ..ToolServer::default()
        };
        let mut found = String::new();
        server.each_secret("docs", &mut |_, entry, _| found = entry.to_lowercase());
        found
    };
    let one = entry("https://a.example/TeamA", "K");
    assert_eq!(one, entry("https://a.example/TeamA", "K"));
    assert_ne!(one, entry("https://a.example/teama", "K"));
    assert_ne!(one, entry("https://a.example/TeamA", "k"));
}
