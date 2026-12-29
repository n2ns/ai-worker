//! Those on this computer who can get the tasks of the user: the worker within Mr Six, and Claude Code.

use crate::{
    builtin::Builtin,
    claude_helper::{CLAUDE_CODE, ClaudeHelper},
};
use nexus_core::{Helper, Host, Staff, Tool, Worker};
use nexus_language::tr;
use std::{
    collections::BTreeMap,
    sync::{Arc, OnceLock},
};

/// How many tasks the worker within Mr Six does at the same time.
const PLACES: usize = 4;
/// How much the brain gets to know about the tools: of each service, and of each tool.
const TOOLS: usize = 8;
const SHORT: usize = 40;
/// The description of a tool without a service, such as the one that lists the skills.
const FULL: usize = 400;

pub struct Crew {
    pub builtin: Option<Arc<Builtin>>,
    pub claude_code: Option<Arc<ClaudeHelper>>,
}

/// The name of the worker within Mr Six. Tasks belong to a name, so it stays as it is when the user
/// changes the language, until the next start.
pub fn builtin_name() -> &'static str {
    static NAME: OnceLock<String> = OnceLock::new();
    NAME.get_or_init(|| tr!("内置", "Built-in"))
}
impl Staff for Crew {
    /// The one within Mr Six needs nothing else to be installed, so it comes first.
    fn helpers(&self) -> Vec<Helper> {
        let builtin = self.builtin.as_ref().and_then(|builtin| describe(builtin));
        let claude_code = self.claude_code.as_ref().and_then(|it| it.helper());
        builtin.into_iter().chain(claude_code).collect()
    }

    fn worker(&self, name: &str) -> Option<Arc<dyn Worker>> {
        if name == builtin_name() {
            return self.builtin.clone().map(|builtin| builtin as _);
        }
        let claude_code = self.claude_code.clone().filter(|_| name == CLAUDE_CODE);
        claude_code.map(|it| it as _)
    }
}

/// The worker within Mr Six. None if it has no model or nothing to work with.
fn describe(worker: &Builtin) -> Option<Helper> {
    if !worker.ready() {
        return None;
    }
    let toolboxes = worker.toolboxes.iter();
    let tools: Vec<_> = toolboxes.flat_map(|toolbox| toolbox.tools()).collect();
    if tools.is_empty() {
        return None;
    }
    Some(Helper {
        name: builtin_name().into(),
        about: list(&tools),
        places: PLACES,
        named_only: false,
        himself: true,
        talks: false,
        client: None,
        host: Some(Host::here()),
    })
}

/// Name the services with their tools. The name of a tool begins with its service and `__`.
fn list(tools: &[Tool]) -> String {
    let mut services = BTreeMap::<&str, Vec<String>>::new();
    let mut unnamed = Vec::new();
    let mut others = Vec::new();
    for tool in tools {
        match tool.name.split_once("__") {
            Some((service, name)) if !service.trim_matches('_').is_empty() => {
                let text = shorten(&tool.description, SHORT);
                let text = if text.is_empty() {
                    name.into()
                } else {
                    format!("{name} ({text})")
                };
                services.entry(service).or_default().push(text);
            }
            Some(_) => {
                let text = shorten(&tool.description, SHORT);
                let entry = if text.is_empty() {
                    tool.name.clone()
                } else {
                    format!("{} ({text})", tool.name)
                };
                unnamed.push(entry);
            }
            None => {
                let text = shorten(&tool.description, FULL);
                others.push(format!("{}: {text}", tool.name));
            }
        }
    }
    let mut parts = Vec::new();
    for (service, mut names) in services {
        let more = names.len().saturating_sub(TOOLS);
        names.truncate(TOOLS);
        if more > 0 {
            names.push(format!("and {more} more"));
        }
        parts.push(format!("{service}: {}", names.join(", ")));
    }
    if !unnamed.is_empty() {
        let limit = TOOLS * 4;
        let more = unnamed.len().saturating_sub(limit);
        unnamed.truncate(limit);
        if more > 0 {
            unnamed.push(format!("and {more} more"));
        }
        parts.push(format!("MCP tools: {}", unnamed.join(", ")));
    }
    parts.extend(others);
    format!(
        "Mr Six himself, for everything that these tools can do. It works on this computer with these tools, services and skills. {}",
        parts.join(". ")
    )
}

/// The beginning of a text in one line.
fn shorten(text: &str, limit: usize) -> String {
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    match text.char_indices().nth(limit) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nexus_core::{Brain, Cancel, Contact, Delta, Error, Message, Output, Toolbox};
    use serde_json::{Value, json};
    use std::sync::Mutex;

    struct Nobody;
    impl Worker for Nobody {
        fn run(&self, _: &str, _: &Cancel, _: &mut dyn Contact) -> Result<String, Error> {
            unreachable!()
        }
    }
    impl Brain for Nobody {
        fn answer(
            &self,
            _: &[Message],
            _: &[Tool],
            _: &Cancel,
            _: &mut dyn FnMut(Delta),
        ) -> Result<(), Error> {
            unreachable!()
        }
    }
    impl Contact for Nobody {
        fn progress(&mut self, _: String) {}
    }

    struct Names(Arc<Mutex<Vec<&'static str>>>);
    impl Toolbox for Names {
        fn tools(&self) -> Vec<Tool> {
            let names = self.0.lock().unwrap();
            names.iter().map(|name| tool(name, "")).collect()
        }
        fn call(&self, _: &str, _: &str, _: &Value, _: &Cancel) -> Result<Output, Error> {
            unreachable!()
        }
    }

    fn tool(name: &str, description: &str) -> Tool {
        Tool {
            name: name.into(),
            description: description.into(),
            parameters: json!({}),
        }
    }

    #[test]
    fn the_one_within_nexus_needs_a_model_and_tools() {
        let names = Arc::new(Mutex::new(Vec::new()));
        let brain = Arc::new(Mutex::new(Some(Arc::new(Nobody) as Arc<dyn Brain>)));
        let crew = Crew {
            builtin: Some(Arc::new(Builtin {
                brain: brain.clone(),
                toolboxes: vec![Arc::new(Names(names.clone()))],
                rules: Arc::new(nexus_core::own_rules::NoRules),
                hooks: None,
                permissions: None,
                saved: None,
            })),
            claude_code: None,
        };
        let who = |crew: &Crew| -> Vec<String> {
            let helpers = crew.helpers().into_iter();
            helpers.map(|helper| helper.name).collect()
        };
        // Without a model or without tools, there is nothing that it could do.
        assert!(who(&crew).is_empty());
        names.lock().unwrap().push("mail__send");
        assert_eq!(who(&crew), ["内置"]);
        *brain.lock().unwrap() = None;
        assert!(who(&crew).is_empty());
        *brain.lock().unwrap() = Some(Arc::new(Nobody));
        names.lock().unwrap().clear();
        assert!(who(&crew).is_empty());
        assert!(crew.worker("somebody else").is_none());
    }

    #[test]
    fn names_the_services_and_only_some_of_their_tools() {
        let mut tools: Vec<_> = (0..10).map(|n| tool(&format!("mail__t{n}"), "")).collect();
        tools.push(tool("map__find", &"长".repeat(100)));
        tools.push(tool("read_skill", "tidy:\n  cleans up"));
        let about = list(&tools);
        assert!(about.contains("mail: t0, t1") && about.contains("t7, and 2 more"));
        assert!(about.contains(&format!("map: find ({}…)", "长".repeat(SHORT))));
        assert!(about.contains("read_skill: tidy: cleans up"));
    }

    #[test]
    fn chinese_mcp_service_does_not_produce_empty_service_name() {
        // Two Chinese MCP services cleaned by mcp::names produce names starting with "__".
        let tools = vec![
            tool("______-11111111", "查询天气"),
            tool("______-22222222", "查看日历"),
        ];
        let about = list(&tools);
        assert!(
            !about.contains(". : ") && !about.contains("one. : "),
            "must not emit an empty service name prefix: {about}"
        );
    }
}
