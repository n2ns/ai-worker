//! Loading, closing and failing modules, and how a client and a worker share them through the Host.

use nexus_module::{
    Button, Call, Command, Context, Error, Event, Loader, Module, Modules, Page, Plugin, Row,
    State,
    program::Data,
    testing::{FakeHost, FakeProgram, client, until, worker},
};
use serde_json::{Value, json};
use std::{
    fs,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

fn stuck() -> ! {
    loop {
        thread::park();
    }
}

/// Does what its commands are called.
struct Doer(Context);

impl Module for Doer {
    fn commands(&self) -> Vec<Command> {
        let command = |name: &str| Command {
            name: name.into(),
            description: String::new(),
            parameters: json!({"type": "object"}),
            ..Command::default()
        };
        ["echo", "count", "panic", "hang"].map(command).into()
    }

    fn call(&mut self, call: &Call) -> Result<String, Error> {
        match call.command.as_str() {
            "echo" => Ok(format!("{} {:?}", call.arguments["text"], call.said)),
            "count" => {
                thread::sleep(Duration::from_millis(100));
                let count = self.0.get("count")?.and_then(|count| count.as_u64());
                self.0.put("count", json!(count.unwrap_or(0) + 1))?;
                Ok("counted".into())
            }
            "hang" => stuck(),
            _ => panic!("on purpose"),
        }
    }

    fn background(&mut self, _: &str) -> Option<String> {
        Some("I am here.".into())
    }
}

fn doer(context: Context) -> Result<Box<dyn Module>, Error> {
    Ok(Box::new(Doer(context)))
}

const fn plugin(
    name: &'static str,
    loader: Loader,
    start: fn(Context) -> Result<Box<dyn Module>, Error>,
) -> Plugin {
    Plugin {
        name,
        loader,
        start,
    }
}

const GOOD: Plugin = plugin("good", Loader::Client, doer);
const BAD: Plugin = plugin("bad", Loader::Client, doer);
const FAR: Plugin = plugin("far", Loader::Worker, doer);
const FAR_TOO: Plugin = plugin("far-too", Loader::Worker, doer);

fn state(modules: &Modules, name: &str) -> State {
    let mut states = modules.states().into_iter();
    states.find(|(one, _)| *one == name).unwrap().1
}

fn names(texts: Vec<(String, String)>) -> Vec<String> {
    texts.into_iter().map(|(name, _)| name).collect()
}

fn has(modules: &Modules, command: &str) -> bool {
    modules.commands().iter().any(|one| one.name == command)
}

fn keys(host: &FakeHost, prefix: &str) -> Vec<String> {
    let items = host.list("modules", prefix).unwrap().into_iter();
    items.map(|(key, _)| key).collect()
}

fn works(modules: &Modules, name: &str) {
    let echo = modules.call(&format!("{name}__echo"), json!({"text": 1}), &["hi".into()]);
    assert_eq!(echo.unwrap(), r#"1 ["hi"]"#);
}

#[test]
fn a_module_that_cannot_start_leaves_the_others_alone() {
    let (host, program) = Default::default();
    let all = [
        plugin("error", Loader::Client, |_| Err("no luck".into())),
        plugin("panic", Loader::Client, |_| panic!("on purpose")),
        plugin("stuck", Loader::Client, |_| stuck()),
        plugin("modules", Loader::Client, doer),
        plugin("Wrong", Loader::Client, doer),
        GOOD,
    ];
    let modules = client(&all, &host, &program);
    until("good runs", || state(&modules, "good") == State::Open);
    let failed = |name, text| {
        until(
            name,
            || matches!(state(&modules, name), State::Failed(error) if error.contains(text)),
        )
    };
    failed("error", "no luck");
    failed("panic", "on purpose");
    failed("modules", "cannot be the name");
    failed("Wrong", "cannot be the name");
    assert_eq!(state(&modules, "stuck"), State::Starting);
    works(&modules, "good");
    assert_eq!(names(modules.background("hi")), ["good"]);
}

#[test]
fn a_module_that_panics_or_hangs_leaves_the_others_alone_and_can_be_opened_again() {
    let (host, program) = Default::default();
    let modules = client(&[BAD, GOOD], &host, &program);
    until("both run", || modules.commands().len() == 8);

    let error = modules.call("bad__panic", json!({}), &[]).unwrap_err();
    assert!(error.contains("ended"), "{error}");
    until(
        "it has failed",
        || matches!(state(&modules, "bad"), State::Failed(error) if error.contains("on purpose")),
    );
    assert!(!has(&modules, "bad__echo"));
    works(&modules, "good");
    modules.open("bad");
    until("it is back", || has(&modules, "bad__echo"));

    let start = Instant::now();
    let error = modules.call("bad__hang", json!({}), &[]).unwrap_err();
    assert!(error.contains("not answered in time"), "{error}");
    assert!(start.elapsed() < Duration::from_secs(3));
    let start = Instant::now();
    assert_eq!(names(modules.background("hi")), ["good"]);
    assert!(start.elapsed() < Duration::from_secs(1));
    works(&modules, "good");

    // The stuck thread stays, but the module gets a new one.
    modules.close("bad");
    assert_eq!(state(&modules, "bad"), State::Closed);
    modules.open("bad");
    until("it is back", || has(&modules, "bad__echo"));
    works(&modules, "bad");
}

#[test]
fn a_closed_module_can_do_nothing_until_it_is_opened() {
    static EVENTS: AtomicUsize = AtomicUsize::new(0);
    struct Thread;
    impl Module for Thread {
        fn event(&mut self, event: &Event) {
            if *event == Event::Connected {
                EVENTS.fetch_add(1, Ordering::SeqCst);
            }
        }
    }
    // It goes on in a thread of its own, which ends when it can write no more.
    let start = |context: Context| -> Result<Box<dyn Module>, Error> {
        thread::spawn(move || {
            let mut count = 0;
            while context.put("beat", json!(count)).is_ok() {
                count += 1;
                thread::sleep(Duration::from_millis(5));
            }
        });
        Ok(Box::new(Thread))
    };
    let (host, program): (Arc<FakeHost>, _) = Default::default();
    let modules = client(
        &[plugin("thread", Loader::Client, start), GOOD],
        &host,
        &program,
    );
    modules.tell(Event::Connected);
    until("it knows", || EVENTS.load(Ordering::SeqCst) == 1);
    until("it writes", || {
        host.get("thread", "beat").unwrap().is_some()
    });
    modules.close("thread");
    thread::sleep(Duration::from_millis(50));
    let beat = host.get("thread", "beat").unwrap();
    thread::sleep(Duration::from_millis(50));
    assert_eq!(host.get("thread", "beat").unwrap(), beat);
    until("good runs", || has(&modules, "good__echo"));
    works(&modules, "good");
    modules.open("thread");
    until("it knows again", || EVENTS.load(Ordering::SeqCst) == 2);
}

#[test]
fn a_worker_offers_only_what_runs_and_cleans_up_what_is_left() {
    let (host, program): (Arc<FakeHost>, _) = Default::default();
    let call =
        json!({"module": "far", "command": "count", "arguments": {}, "said": [], "until": 1});
    let answer = |until: u64| json!({"result": {"Ok": "x"}, "until": until});
    for (key, value) in [
        ("offer/removed", json!({"commands": []})),
        ("call/old", call),
        ("answer/old", answer(1)),
        ("answer/of-another-client", answer(u64::MAX)),
    ] {
        host.put("modules", key, value).unwrap();
    }
    let far = worker(&[FAR, FAR_TOO], &host, &program);
    let near = client(&[], &host, &program);
    until("the offers", || {
        keys(&host, "offer/") == ["offer/far", "offer/far-too"]
    });
    until("no old call", || keys(&host, "call/").is_empty());
    until("no old answer", || {
        keys(&host, "answer/") == ["answer/of-another-client"]
    });
    assert_eq!(host.get("far", "count").unwrap(), None);

    // Closed and opened, also while the Host is not there.
    until("both are there", || near.commands().len() == 8);
    far.close("far");
    until("it is gone", || !has(&near, "far__echo"));
    works(&near, "far-too");
    host.leave();
    far.open("far");
    far.close("far-too");
    until("it runs", || state(&far, "far") == State::Open);
    let error = near.call("far-too__echo", json!({}), &[]).unwrap_err();
    assert!(error.contains("cannot be reached"), "{error}");
    host.come();
    until("the offers", || keys(&host, "offer/") == ["offer/far"]);
    until("the change", || {
        has(&near, "far__echo") && !has(&near, "far-too__echo")
    });
    works(&near, "far");
}

#[test]
fn a_far_module_that_panics_or_hangs_leaves_the_others_alone() {
    let (host, program) = Default::default();
    let _far = worker(&[FAR, FAR_TOO], &host, &program);
    let near = client(&[GOOD], &host, &program);
    until("all are there", || near.commands().len() == 12);
    let error = near.call("far__panic", json!({}), &[]).unwrap_err();
    assert!(error.contains("ended"), "{error}");
    until("it is gone", || !has(&near, "far__echo"));
    works(&near, "far-too");
    let error = near.call("far-too__hang", json!({}), &[]).unwrap_err();
    assert!(error.contains("not answered in time"), "{error}");
    works(&near, "good");
}

#[test]
fn a_call_is_carried_out_once_even_if_the_connection_breaks() {
    let (host, program): (Arc<FakeHost>, _) = Default::default();
    let _far = worker(&[FAR], &host, &program);
    let near = client(&[], &host, &program);
    until("it is there", || has(&near, "far__count"));
    // Everything is told again and again while the call is on its way and carried out.
    thread::scope(|scope| {
        let call = scope.spawn(|| near.call("far__count", json!({}), &[]));
        while !call.is_finished() {
            host.come();
            thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(call.join().unwrap().unwrap(), "counted");
    });
    // The same call comes again, as in what the Host has told before it was deleted.
    let far = json!({"module": "far", "command": "count", "arguments": {}, "said": [], "until": u64::MAX / 2});
    for _ in 0..2 {
        host.put("modules", "call/twice", far.clone()).unwrap();
    }
    until("both have run", || {
        host.get("far", "count").unwrap() == Some(json!(2))
    });
    thread::sleep(Duration::from_millis(300));
    assert_eq!(host.get("far", "count").unwrap(), Some(json!(2)));
    until("nothing is left", || {
        keys(&host, "call/").is_empty() && keys(&host, "answer/") == ["answer/twice"]
    });
}

#[test]
fn a_call_that_no_worker_takes_ends_in_time_and_is_never_carried_out() {
    let (host, program): (Arc<FakeHost>, _) = Default::default();
    let far = worker(&[FAR], &host, &program);
    let near = client(&[], &host, &program);
    until("it is there", || has(&near, "far__count"));
    drop(far);
    thread::sleep(Duration::from_millis(50));
    let start = Instant::now();
    let error = near.call("far__count", json!({}), &[]).unwrap_err();
    assert!(error.contains("does not respond"), "{error}");
    assert!((900..3000).contains(&start.elapsed().as_millis()));
    assert_eq!(keys(&host, ""), ["offer/far"]);
    let _far = worker(&[FAR], &host, &program);
    works(&near, "far");
    assert_eq!(host.get("far", "count").unwrap(), None);
}

#[test]
fn what_a_far_module_says_is_said_by_one_client() {
    struct Talker(Context);
    impl Module for Talker {
        fn event(&mut self, event: &Event) {
            if *event == Event::Connected {
                self.0.say("Hello!").unwrap();
            }
        }
    }
    let start = |context| -> Result<Box<dyn Module>, Error> { Ok(Box::new(Talker(context))) };
    let (host, program): (Arc<FakeHost>, Arc<FakeProgram>) = Default::default();
    let other: Arc<FakeProgram> = Default::default();
    let far = worker(&[plugin("talker", Loader::Worker, start)], &host, &program);
    let near = client(&[], &host, &program);
    let _second = client(&[], &host, &other);
    far.tell(Event::Connected);
    let says = |program: &FakeProgram| program.says.lock().unwrap().clone();
    until("both have it", || {
        says(&program).len() == 1 && says(&other).len() == 1
    });
    let (id, module, text) = says(&program).remove(0);
    assert_eq!((module.as_str(), text.as_str()), ("talker", "Hello!"));
    host.come();
    near.spoken(&id);
    until("the other one is quiet", || says(&other).is_empty());
    assert_eq!(keys(&host, "say/"), Vec::<String>::new());
    host.come();
    thread::sleep(Duration::from_millis(50));
    assert_eq!(says(&program).len(), 1);
}

#[test]
fn no_module_sees_the_data_of_another() {
    let (host, program): (Arc<FakeHost>, _) = Default::default();
    let modules = client(&[GOOD, BAD], &host, &program);
    until("both run", || modules.commands().len() == 8);
    modules.call("good__count", Value::Null, &[]).unwrap();
    modules.call("good__count", Value::Null, &[]).unwrap();
    modules.call("bad__count", Value::Null, &[]).unwrap();
    assert_eq!(host.get("good", "count").unwrap(), Some(json!(2)));
    assert_eq!(host.get("bad", "count").unwrap(), Some(json!(1)));
}

/// Has a light that can be put out only while it is on, and a page with buttons.
struct Lamp {
    context: Context,
    on: bool,
    /// The last that it says.
    says: Option<String>,
}

fn lamp(context: Context) -> Result<Box<dyn Module>, Error> {
    let (on, says) = (false, None);
    Ok(Box::new(Lamp { context, on, says }))
}

impl Module for Lamp {
    fn commands(&self) -> Vec<Command> {
        let command = |name: &str, phrase: &str| Command {
            name: name.into(),
            phrases: vec![phrase.into()],
            ..Command::default()
        };
        let on = command("on", "开灯");
        let off = self.on.then(|| command("off", "关灯吧"));
        [on].into_iter().chain(off).collect()
    }

    fn call(&mut self, call: &Call) -> Result<String, Error> {
        self.on = call.command == "on";
        if self.on {
            self.says = Some(self.context.say("The light is on.")?);
        } else if let Some(says) = self.says.take() {
            self.context.hush(&says)?;
        }
        Ok(format!("{} {} {:?}", self.on, call.arguments, call.said))
    }

    fn list(&self) -> Option<Page> {
        let button = |command: &str, from: &str| Button {
            text: format!("Turn {command}"),
            command: command.into(),
            arguments: json!({"from": from}),
        };
        let row = Row {
            text: "Lamp".into(),
            buttons: vec![button("on", "row")],
            ..Row::default()
        };
        let buttons = self.on.then(|| button("off", "page"));
        Some(Page {
            title: "Light".into(),
            rows: vec![row],
            buttons: buttons.into_iter().collect(),
        })
    }
}

/// Phrases, buttons and taking back what is not said yet, with the lamp in either program.
fn uses_the_lamp(near: &Modules, says: &FakeProgram) {
    let says = || says.says.lock().unwrap().len();
    until("it is there", || has(near, "lamp__on"));
    assert_eq!(near.phrase("关灯吧"), None);
    let on = near.phrase(" “开灯。” ").unwrap();
    assert_eq!(on, "lamp__on");
    let done = near.call(&on, json!({}), &["开灯。".into()]).unwrap();
    assert_eq!(done, r#"true {} ["开灯。"]"#);
    until("off is offered", || {
        near.phrase("关灯吧！").as_deref() == Some("lamp__off")
    });
    until("it says so", || says() == 1);
    for words in ["快关灯吧", "关灯，吧", "关灯", "。", ""] {
        assert_eq!(near.phrase(words), None, "{words}");
    }

    let page = || near.lists().remove(0).1;
    until("the button", || !page().buttons.is_empty());
    let press = |button: &Button| near.call(&button.command, button.arguments.clone(), &[]);
    let off = press(&page().buttons[0]).unwrap();
    assert_eq!(off, r#"false {"from":"page"} []"#);
    until("it is taken back", || says() == 0);
    until("nothing is offered", || {
        near.phrase("关灯吧").is_none() && page().buttons.is_empty()
    });
    let on = press(&page().rows[0].buttons[0]).unwrap();
    assert_eq!(on, r#"true {"from":"row"} []"#);
}

#[test]
fn phrases_and_buttons_work_without_the_chat_model() {
    let (host, program) = Default::default();
    let near = client(&[plugin("lamp", Loader::Client, lamp)], &host, &program);
    uses_the_lamp(&near, &program);
}

#[test]
fn phrases_and_buttons_of_a_far_module_work_too() {
    let (host, program): (_, Arc<FakeProgram>) = Default::default();
    let far = worker(&[plugin("lamp", Loader::Worker, lamp)], &host, &program);
    let near = client(&[], &host, &program);
    uses_the_lamp(&near, &program);
    far.close("lamp");
    until("it is gone", || near.phrase("开灯").is_none());
}

#[test]
fn every_module_has_a_directory_that_stays() {
    let start = |context: Context| -> Result<Box<dyn Module>, Error> {
        let file = context.directory()?.join("starts");
        let starts = fs::read_to_string(&file).unwrap_or_default() + "x";
        fs::write(&file, &starts)?;
        context.put("starts", json!([file, starts]))?;
        Ok(Box::new(Doer(context)))
    };
    let (host, program): (Arc<FakeHost>, Arc<FakeProgram>) = Default::default();
    let all = [
        plugin("one", Loader::Client, start),
        plugin("two", Loader::Client, start),
    ];
    let starts = |name| host.get(name, "starts").unwrap().unwrap_or_default();
    for count in ["x", "xx"] {
        let modules = client(&all, &host, &program);
        until("both run", || modules.commands().len() == 8);
        assert_eq!([&starts("one")[1], &starts("two")[1]], [count; 2]);
    }
    assert_ne!(starts("one")[0], starts("two")[0]);
    assert!(starts("one")[0].as_str().unwrap().contains("one"));
}
