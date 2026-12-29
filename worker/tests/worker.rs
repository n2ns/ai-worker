//! The worker against a real Host: with a stand-in for its work, and in `helpers` as the user runs it.

mod helpers;
mod support;

use nexus_link::LinkError;
use nexus_module::{Limits, Loader, Modules, Setup, testing::FakeProgram};
use nexus_module_data::HostData;
use serde_json::json;
use std::{
    fs,
    net::TcpListener,
    process::Command,
    sync::Arc,
    time::{Duration, Instant},
};
use support::{Asker, Dir, Host, Way, Worker, until};

/// Not a test, but what the program of the tests with the stand-in runs.
#[test]
fn as_a_worker() {
    support::as_a_worker();
}

#[test]
fn a_task_from_another_session_is_done_and_reported() {
    let host = Host::start();
    let (asker, root) = (Asker::new(&host), Dir::new());
    let worker = Worker::start(&host.address, &root.0);
    until("the worker is online", || asker.online());

    let good = asker.assign("Find the file.");
    assert_eq!(asker.result(&good, "completed")["report"], "Find the file.");
    let bad = asker.assign("#fail on purpose");
    assert_eq!(asker.result(&bad, "failed")["report"], "#fail on purpose");
    let long = asker.assign(&"长".repeat(3000));
    let dispatch = asker.result(&long, "completed");
    let file = dispatch["result_uri"].as_str().unwrap();
    assert_eq!(fs::read_to_string(file).unwrap(), "长".repeat(3000));
    assert_eq!(asker.told(&good), 1);

    worker.end();
    if cfg!(unix) {
        assert!(!asker.online());
    }
}

#[test]
fn tasks_assigned_while_the_worker_is_closed_are_done_once_each() {
    let host = Host::start();
    let (asker, root) = (Asker::new(&host), Dir::new());
    let worker = Worker::start(&host.address, &root.0);
    until("the worker is online", || asker.online());
    worker.end();

    let tasks = ["one", "two", "three"].map(|brief| asker.assign(brief));
    let worker = Worker::start(&host.address, &root.0);
    for (id, brief) in tasks.iter().zip(["one", "two", "three"]) {
        assert_eq!(asker.result(id, "completed")["report"], brief);
        assert_eq!(worker.count(&format!("{id} begins")), 1);
    }
    let log = worker.log.lock().unwrap().join("\n");
    let begins = tasks.each_ref().map(|id| log.find(&format!("{id} begins")));
    assert!(begins.is_sorted(), "{log}");
}

#[test]
fn an_uninstalled_worker_gets_no_tasks_until_it_is_there_again() {
    let host = Host::start();
    let (asker, root) = (Asker::new(&host), Dir::new());
    let worker = Worker::start(&host.address, &root.0);
    until("the worker is online", || asker.online());
    // The Host still counts it as there.
    worker.kill();
    let leave = |host: &str| {
        let begin = Instant::now();
        let mut command = Command::new(env!("CARGO_BIN_EXE_nexus-worker"));
        command.args(["--leave", "--host", host, "--root"]);
        let status = command.arg(root.0.join("none")).status().unwrap();
        assert!(begin.elapsed() < Duration::from_secs(8));
        assert!(!root.0.join("none").exists());
        status.code()
    };
    assert_eq!(leave(&host.address), Some(0));
    let args = json!({"to": "mr-six:worker", "brief": "nobody does it"});
    let refused = asker.session.call("assign_task", args);
    assert!(
        matches!(refused, Err(LinkError::Refused { status: 410, .. })),
        "{refused:?}"
    );
    // A second time, too.
    assert_eq!(leave(&host.address), Some(0));

    let _worker = Worker::start(&host.address, &root.0);
    until("the worker is online", || asker.online());
    asker.result(&asker.assign("again"), "completed");

    // Nobody listens there, or somebody who never answers.
    let silent = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = silent.local_addr().unwrap().to_string();
    assert_eq!(leave(&address), Some(1));
    drop(silent);
    assert_eq!(leave(&address), Some(1));
}

#[test]
fn a_task_whose_worker_was_killed_is_done_after_the_restart() {
    let host = Host::start();
    let (asker, root) = (Asker::new(&host), Dir::new());
    let worker = Worker::start(&host.address, &root.0);
    until("the worker is online", || asker.online());
    let done = asker.assign("done before");
    asker.result(&done, "completed");
    let id = asker.assign("#wait 2 and answer");
    worker.logs(&format!("{id} begins"));
    worker.kill();

    let worker = Worker::start(&host.address, &root.0);
    asker.result(&id, "completed");
    assert_eq!(worker.count("begins"), 1);
    assert_eq!(asker.told(&id), 1);
}

#[test]
fn a_result_that_could_not_be_reported_arrives_once() {
    let host = Host::start();
    let (asker, root) = (Asker::new(&host), Dir::new());
    let way = Way::to(host.address.clone());
    let worker = Worker::start(&way.address, &root.0);
    until("the worker is online", || asker.online());

    let first = asker.assign("#wait 1 first");
    worker.logs(&format!("{first} begins"));
    way.cut();
    worker.logs(&format!("{first} is done"));
    worker.logs("cannot reach the Host");
    assert_eq!(asker.task(&first)["status"], "running");
    way.restore();
    asker.result(&first, "completed");
    assert_eq!(worker.count("begins"), 1);

    // The same, but the worker ends before the Host is back.
    let second = asker.assign("#wait 1 second");
    worker.logs(&format!("{second} begins"));
    way.cut();
    worker.logs(&format!("the result of task {second} waits"));
    worker.kill();
    way.restore();
    let worker = Worker::start(&way.address, &root.0);
    asker.result(&second, "completed");
    let third = asker.assign("third");
    asker.result(&third, "completed");
    assert_eq!(worker.count("begins"), 1);
    assert_eq!(asker.told(&second), 1);
}

#[test]
fn cancelled_tasks_are_given_up() {
    let host = Host::start();
    let (asker, root) = (Asker::new(&host), Dir::new());
    let worker = Worker::start(&host.address, &root.0);
    until("the worker is online", || asker.online());

    let running = asker.assign("#wait 600");
    let waiting = asker.assign("never");
    let last = asker.assign("last");
    worker.logs(&format!("{running} begins"));
    for id in [&waiting, &running] {
        let args = json!({"taskId": id});
        asker.session.call("cancel_task", args).unwrap();
    }
    asker.result(&last, "completed");
    assert_eq!(worker.count(&format!("{waiting} begins")), 0);
    for (id, status) in [(&running, "accepted"), (&waiting, "assigned")] {
        let task = asker.task(id);
        assert_eq!(task["status"], "cancelled");
        assert_eq!(task["dispatch"]["status"], status);
    }
}

#[test]
fn the_modules_of_the_worker_work_from_another_program() {
    let host = Host::start();
    let (asker, root) = (Asker::new(&host), Dir::new());
    let worker = Worker::start(&host.address, &root.0);
    let link = Arc::new(host.link("client"));
    let offered = || -> Vec<String> {
        let offers = link.list("modules", "offer/").unwrap().into_iter();
        offers
            .map(|(key, _)| key["offer/".len()..].into())
            .collect()
    };
    let all = nexus_modules_installed::examples().into_iter();
    let own = all.filter(|plugin| plugin.loader == Loader::Worker);
    let own: Vec<String> = own.map(|plugin| plugin.name.into()).collect();
    assert!(!own.is_empty());
    until("the offers", || offered() == own);

    let program: Arc<FakeProgram> = Default::default();
    let setup = Setup {
        plugins: nexus_modules_installed::examples().into(),
        closed: Vec::new(),
        data: Arc::new(HostData(link.clone())),
        services: program.clone(),
        limits: Limits::default(),
    };
    let client = Modules::client(setup, program.clone());
    let set = "example-timer__set";
    until("the command", || {
        client.commands().iter().any(|command| command.name == set)
    });
    let arguments = json!({"text": "Tea is ready.", "seconds": 0});
    client.call(set, arguments, &[]).unwrap();
    let says = |text: &str| {
        let says = program.says.lock().unwrap();
        says.iter().any(|(_, _, said)| said == text)
    };
    until("it speaks", || says("Tea is ready."));
    // The module hears of the tasks as well.
    let id = asker.assign("Look.");
    asker.result(&id, "completed");
    until("it tells", || {
        says("The task “Look.” is now running.") && says("The task “Look.” is now completed.")
    });
    worker.end();

    let closed = json!(own).to_string();
    fs::write(root.0.join("closed-modules.json"), closed).unwrap();
    let _worker = Worker::start(&host.address, &root.0);
    until("no offers", || offered().is_empty());
}

#[test]
fn upgrade_finishes_and_reports_the_task_before_the_next_worker_takes_over() {
    let host = Host::start();
    let (asker, root) = (Asker::new(&host), Dir::new());
    let way = Way::to(host.address.clone());
    let mut old = Worker::supervised(&way.address, &root.0);
    until("the worker is online", || asker.online());
    let first = asker.assign("#wait 1 first");
    old.logs(&format!("{first} begins"));
    let second = asker.assign("second");
    way.cut();
    old.drain();
    old.logs(&format!("the result of task {first} waits"));
    way.restore();
    old.drained();
    asker.result(&first, "completed");
    assert_eq!(old.count(&format!("{second} begins")), 0);
    let new = Worker::start(&host.address, &root.0);
    asker.result(&second, "completed");
    assert_eq!(new.count(&format!("{first} begins")), 0);
}
