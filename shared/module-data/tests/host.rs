//! A module of the worker, used from the client, with a real Host between them.

#[allow(dead_code)]
#[path = "../../link/tests/support/mod.rs"]
mod support;

use nexus_module::{
    Limits, Modules, Setup,
    testing::{FakeProgram, until},
};
use nexus_module_data::HostData;
use nexus_module_example::{NOTES, TIMER};
use serde_json::json;
use std::sync::Arc;
use support::{Host, down};

#[test]
fn a_module_of_the_worker_works_from_the_client_also_after_a_break() {
    let host = Host::start();
    let (link, states) = host.link(&host.relay, "worker");
    let direct = host.relay.another();
    let (other, _others) = host.link(&direct, "client");
    let program: Arc<FakeProgram> = Default::default();
    let setup = |link| Setup {
        plugins: vec![NOTES, TIMER],
        closed: Vec::new(),
        data: Arc::new(HostData(Arc::new(link))),
        services: program.clone(),
        limits: Limits::default(),
    };
    let _worker = Modules::worker(setup(link));
    let client = Modules::client(setup(other), program.clone());
    let set = |text: &str, seconds: u32| {
        let arguments = json!({"text": text, "seconds": seconds});
        client.call("example-timer__set", arguments, &[])
    };
    let rows = || {
        let lists = client.lists();
        let timer = lists.iter().find(|(module, _)| module == "example-timer");
        timer.map_or(0, |(_, page)| page.rows.len())
    };

    until("both are there", || client.commands().len() == 3);
    assert_eq!(set("later", 1000).unwrap(), "The timer is set.");
    until("the list", || rows() == 1);

    host.relay.cut();
    down(&states);
    host.relay.restore();
    until("it works again", || set("Tea is ready.", 0).is_ok());
    until("it speaks", || !program.says.lock().unwrap().is_empty());
    let (id, _, text) = program.says.lock().unwrap()[0].clone();
    assert_eq!(text, "Tea is ready.");
    client.spoken(&id);
    until("only one is left", || rows() == 1);
}
