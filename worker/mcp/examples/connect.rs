//! Connect to a server, show its tools, and use one if its name is given:
//! `cargo run -p nexus-mcp --example connect -- <address or program> [arguments...] [--call <tool> <JSON>]`

use nexus_core::{Cancel, Toolbox};
use nexus_mcp::{Servers, Status};
use nexus_settings::{Config, SignIns, ToolServer};
use std::{env, thread, time::Duration};

fn main() {
    let mut words: Vec<String> = env::args().skip(1).collect();
    let call = words.iter().position(|word| word == "--call");
    let call = call.map(|at| words.split_off(at));
    let mut words = words.into_iter();
    let first = words.next().expect("an address or a program");
    let mut server = ToolServer::default();
    if first.starts_with("http") {
        server.url = first;
    } else {
        server.command = first;
        server.args = words.collect();
    }
    let servers = Servers::new(SignIns::of(&Config::path().expect("the settings")));
    servers.set([("it".into(), server)].into());
    loop {
        match &servers.status()["it"] {
            Status::Ready { tools, .. } => {
                break println!("{} tools: {}", tools.len(), tools.join(", "));
            }
            Status::Failed(text) => return println!("{text}"),
            Status::SignedOut(_) => {
                return println!("it needs a sign-in, which only Mr Six can do");
            }
            _ => thread::sleep(Duration::from_millis(50)),
        }
    }
    if let Some([_, tool, arguments]) = call.as_deref() {
        let tools = servers.tools();
        let Status::Ready { tools: names, .. } = &servers.status()["it"] else {
            return println!("the connection was lost");
        };
        let at = names
            .iter()
            .position(|name| name == tool)
            .expect("a tool that it has");
        let arguments = arguments.parse().expect("the arguments as JSON");
        println!(
            "{:?}",
            servers.call("session", &tools[at].name, &arguments, &Cancel::default())
        );
    }
}
