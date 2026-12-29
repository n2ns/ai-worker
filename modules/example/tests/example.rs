//! The example modules use everything that a module can do.

use nexus_module::{
    Error, Event, Limits, Modules, Setup, Task,
    program::{Data, Services},
    testing::{FakeHost, FakeProgram, client, until, worker},
};
use nexus_module_example::{NOTES, TIMER};
use serde_json::json;
use std::sync::Arc;

type Fakes = (Arc<FakeHost>, Arc<FakeProgram>);

fn rows(modules: &Modules, name: &str) -> Vec<String> {
    let lists = modules.lists().into_iter();
    let mut pages = lists.filter(|(module, _)| module == name);
    let rows = pages.next().map(|(_, page)| page.rows).unwrap_or_default();
    rows.into_iter().map(|row| row.text).collect()
}

fn background(modules: &Modules, words: &str) -> Vec<(String, String)> {
    modules.background(words)
}

fn pair(name: &str, text: &str) -> (String, String) {
    (name.into(), text.into())
}

#[test]
fn the_notes_use_what_a_module_of_the_client_can_do() {
    let (host, program): Fakes = Default::default();
    let modules = client(&[NOTES, TIMER], &host, &program);
    until("it runs", || modules.lists().len() == 1);

    // Connected and disconnected.
    let old = "(The notes may be old: the Host is not there.)";
    assert_eq!(background(&modules, ""), [pair("example-notes", old)]);
    modules.tell(Event::Connected);
    assert_eq!(background(&modules, ""), []);

    // Commands, own data and the list.
    let names: Vec<_> = modules.commands().into_iter().map(|one| one.name).collect();
    assert_eq!(names, ["example-notes__add", "example-notes__forget"]);
    let add = |text: &str| modules.call("example-notes__add", json!({"text": text}), &[]);
    assert_eq!(add("likes tea").unwrap(), "Noted as number 1.");
    assert_eq!(add("likes tea").unwrap(), "This was already noted.");
    assert!(modules.call("example-notes__add", json!({}), &[]).is_err());
    let note = host.get("example-notes", "note/000001").unwrap();
    assert_eq!(note, Some(json!("likes tea")));
    until("the list has it", || {
        rows(&modules, "example-notes") == ["likes tea"]
    });

    // A background that fits the words.
    let tea = [pair("example-notes", "likes tea")];
    assert_eq!(background(&modules, "is there tea"), tea);
    assert_eq!(background(&modules, "what time is it"), []);

    // The user has said something, and the chat model is asked about it.
    *program.answer.lock().unwrap() = Some("has a cat".into());
    modules.tell(Event::Exchange {
        user: "My cat sleeps.".into(),
        assistant: "Good.".into(),
    });
    until("the fact is noted", || {
        rows(&modules, "example-notes") == ["likes tea", "has a cat"]
    });
    assert_eq!(program.asked.lock().unwrap()[0].1, "My cat sleeps.");

    // Changes of the data by others, and everything again after a new connection.
    let forget = |number: u32| {
        let arguments = json!({"number": number});
        modules.call("example-notes__forget", arguments, &[])
    };
    assert!(forget(1).unwrap().contains("likes tea"));
    assert!(forget(1).is_err());
    until("it is forgotten", || {
        rows(&modules, "example-notes") == ["has a cat"]
    });
    host.put("example-notes", "note/000007", json!("sings"))
        .unwrap();
    host.come();
    until("it is there", || {
        rows(&modules, "example-notes") == ["has a cat", "sings"]
    });
}

#[test]
fn the_timer_of_the_worker_works_from_the_client() {
    let (host, program): Fakes = Default::default();
    let (near_program, far_program) = (Arc::new(FakeProgram::default()), program);
    let far = worker(&[NOTES, TIMER], &host, &far_program);
    let near = client(&[NOTES, TIMER], &host, &near_program);
    near.tell(Event::Connected);
    until("both are there", || near.commands().len() == 3);

    let set = |text: &str, seconds: u32, task: bool| {
        let arguments = json!({"text": text, "seconds": seconds, "task": task});
        near.call("example-timer__set", arguments, &[])
    };
    assert_eq!(set("later", 1000, false).unwrap(), "The timer is set.");
    let error = near.call("example-timer__set", json!({"text": "x"}), &[]);
    assert_eq!(error.unwrap_err(), "seconds is missing");
    until("the list has it once", || {
        rows(&near, "example-timer") == ["later"]
    });
    let count = [pair("example-timer", "Timers that are set: 1")];
    until("the background", || background(&near, "") == count);

    // It speaks through the client and hands out a task.
    set("Tea is ready.", 0, false).unwrap();
    set("Clean the table", 0, true).unwrap();
    until("it speaks", || near_program.says.lock().unwrap().len() == 1);
    let (id, module, text) = near_program.says.lock().unwrap()[0].clone();
    assert_eq!(
        (module.as_str(), text.as_str()),
        ("example-timer", "Tea is ready.")
    );
    near.spoken(&id);
    until("nothing is left to say", || {
        host.list("modules", "say/").unwrap().is_empty()
    });
    until("the task", || far_program.tasks.lock().unwrap().len() == 1);
    let task = far_program.tasks.lock().unwrap()[0].clone();
    assert_eq!(task.1, "Clean the table");
    until("only one is left", || {
        rows(&near, "example-timer") == ["later"]
    });

    // A task has changed.
    far.tell(Event::Task(Task {
        id: "task-1".into(),
        title: "Clean the table".into(),
        status: "completed".into(),
        report: String::new(),
    }));
    until("it speaks", || {
        let says = near_program.says.lock().unwrap();
        says.iter()
            .any(|(_, _, text)| text == "The task “Clean the table” is now completed.")
    });

    // Closed and opened again.
    far.close("example-timer");
    until("it is gone", || {
        near.commands().len() == 2 && near.lists().len() == 1 && background(&near, "").is_empty()
    });
    assert!(set("x", 1, false).is_err());
    far.open("example-timer");
    until("it is back with its data", || {
        rows(&near, "example-timer") == ["later"]
    });
}

#[test]
fn a_task_that_cannot_be_handed_out_does_not_hold_up_the_other_timers() {
    struct Nobody;
    impl Services for Nobody {
        fn assign(&self, _: Option<&str>, _: &str, _: &str) -> Result<String, Error> {
            Err("nobody is there".into())
        }

        fn ask(&self, _: &str, _: &str) -> Result<String, Error> {
            Err("no model".into())
        }
    }
    let (host, program): Fakes = Default::default();
    let _far = Modules::worker(Setup {
        plugins: vec![TIMER],
        closed: Vec::new(),
        data: host.clone(),
        services: Arc::new(Nobody),
        limits: Limits::default(),
    });
    let near = client(&[], &host, &program);
    until("it is there", || near.commands().len() == 1);
    for (text, task) in [("Clean the table", true), ("Tea is ready.", false)] {
        let arguments = json!({"text": text, "seconds": 0, "task": task});
        near.call("example-timer__set", arguments, &[]).unwrap();
    }
    until("both are told", || program.says.lock().unwrap().len() == 2);
    let says = program.says.lock().unwrap();
    assert!(says[0].2.contains("Clean the table") && says[0].2.contains("nobody is there"));
    assert_eq!(says[1].2, "Tea is ready.");
}
