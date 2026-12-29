//! Several devices with the same reminders, each with its own connection, directory and clock.

use super::*;
use chrono::{DateTime, NaiveDateTime};
use nexus_module::{
    Modules,
    program::Data,
    testing::{FakeHost, FakeLine, FakeProgram, client_with, until},
};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{
        Arc, LazyLock, Mutex,
        atomic::{AtomicI64, Ordering},
    },
};

const SECOND: i64 = 1000;
const MINUTE: i64 = 60 * SECOND;
const HOUR: i64 = 60 * MINUTE;
/// Nine in the morning, where the clock on the wall shows UTC.
const NINE: i64 = 1_798_362_000_000;

/// Has gone on by so much since nine.
#[derive(Clone, Default)]
struct Hand(Arc<AtomicI64>);

impl Clock for Hand {
    fn now(&self) -> i64 {
        NINE + self.ticks()
    }
    fn ticks(&self) -> i64 {
        self.0.load(Ordering::SeqCst)
    }
    fn local(&self, time: i64) -> NaiveDateTime {
        DateTime::from_timestamp_millis(time).unwrap().naive_utc()
    }
    fn time(&self, local: NaiveDateTime) -> i64 {
        local.and_utc().timestamp_millis()
    }
}

/// The clock of each device, by its directory, because the start of a module takes nothing else.
static HANDS: LazyLock<Mutex<HashMap<PathBuf, Hand>>> = LazyLock::new(Mutex::default);

const TESTED: Plugin = Plugin {
    start: |context| {
        let directory = context.directory()?;
        let hand = HANDS.lock().unwrap()[directory.parent().unwrap()].clone();
        let book = Book::with_clock(&directory, Box::new(hand))?;
        start(context, book)
    },
    ..REMINDERS
};

struct Device {
    line: Arc<FakeLine>,
    program: Arc<FakeProgram>,
    hand: Hand,
    modules: Option<Modules>,
}

impl Device {
    fn new(host: &Arc<FakeHost>, hand: &Hand) -> Self {
        let mut device = Self {
            line: Arc::new(FakeLine::new(host)),
            program: Arc::default(),
            hand: hand.clone(),
            modules: None,
        };
        device.start();
        device
    }

    /// The program starts, once more if it runs.
    fn start(&mut self) {
        use nexus_module::program::Services;
        let directory = self.program.directory().unwrap();
        HANDS.lock().unwrap().insert(directory, self.hand.clone());
        self.stop();
        self.program.says.lock().unwrap().clear();
        let modules = client_with(&[TESTED], self.line.clone(), &self.program);
        until("it runs", || !modules.lists().is_empty());
        self.modules = Some(modules);
    }

    /// The program ends, and so do the threads of the module, which use its directory.
    fn stop(&mut self) {
        self.modules = None;
        until("it has ended", || Arc::strong_count(&self.program) == 1);
    }

    /// What is not said yet is taken back, because of what another device has done.
    fn gets_quiet(&self) {
        until("it is quiet", || self.says().is_empty());
        // The page comes right after that, and before the answer to another call.
        self.says();
    }

    fn modules(&self) -> &Modules {
        self.modules.as_ref().unwrap()
    }

    fn call(&self, command: &str, arguments: Value, said: &str) -> String {
        let command = format!("reminders__{command}");
        let said = [said.to_string()];
        self.modules().call(&command, arguments, &said).unwrap()
    }

    fn remind(&self, when: &str, text: &str) {
        self.call("set", json!({"when": when, "text": text}), when);
    }

    /// The user says this, and it does not go to the chat model.
    fn answer(&self, words: &str) {
        let command = self.modules().phrase(words).unwrap();
        let said = [words.to_string()];
        self.modules().call(&command, json!({}), &said).unwrap();
    }

    fn page(&self) -> Page {
        self.modules().lists().remove(0).1
    }

    fn rows(&self) -> Vec<String> {
        let rows = self.page().rows.into_iter();
        rows.map(|row| format!("{} | {}", row.text, row.detail))
            .collect()
    }

    /// What is to be said and was not taken back, after a look at the clock.
    fn says(&self) -> Vec<String> {
        self.modules().tell(Event::Connected);
        // This is answered after the look.
        self.call("list", json!({}), "");
        let says = self.program.says.lock().unwrap();
        says.iter().map(|(_, _, text)| text.clone()).collect()
    }
}

impl Drop for Device {
    fn drop(&mut self) {
        if !thread::panicking() {
            self.stop();
        }
    }
}

/// Two devices that are connected, and the clock of both.
fn two() -> (Arc<FakeHost>, Hand, Device, Device) {
    let (host, hand) = (Arc::default(), Hand::default());
    let (one, other) = (Device::new(&host, &hand), Device::new(&host, &hand));
    (host, hand, one, other)
}

fn pass(hand: &Hand, time: i64) {
    hand.0.fetch_add(time, Ordering::SeqCst);
}

fn records(host: &FakeHost) -> Vec<Value> {
    let all = host.list("reminders", "").unwrap().into_iter();
    all.map(|(_, value)| value).collect()
}

const STOVE: &str = "到点了，提醒你：关火。";

#[test]
fn both_ring_until_one_is_answered() {
    let (host, hand, one, other) = two();
    one.remind("十分钟后", "关火");
    until("the other has it", || other.rows() == ["关火 | 今天 09:10"]);
    // Nothing is taken for an answer yet.
    assert_eq!(one.modules().phrase("知道了"), None);
    pass(&hand, 10 * MINUTE);
    assert_eq!(one.says(), [STOVE]);
    assert_eq!(other.says(), [STOVE]);
    let open = "关火 | 响过了，还没回应 · 今天 09:11";
    assert_eq!(other.rows(), [open]);
    // The next time takes the place of what was not said yet.
    pass(&hand, MINUTE);
    assert_eq!(one.says(), ["再提醒你一次：关火。"]);

    one.answer("过五分钟再叫我。");
    assert_eq!(one.says(), [""; 0]);
    other.gets_quiet();
    assert_eq!(other.rows(), ["关火 | 今天 09:16"]);
    pass(&hand, 5 * MINUTE);
    assert_eq!(one.says(), [STOVE]);
    assert_eq!(other.says(), [STOVE]);

    other.answer("知道了！");
    one.gets_quiet();
    assert!(one.rows().is_empty() && other.rows().is_empty());
    assert_eq!(one.modules().phrase("知道了"), None);
    let left = records(&host);
    assert!(left.len() == 1 && left[0].get("reminder").is_none());
    // It is forgotten after a month.
    pass(&hand, 31 * 24 * HOUR);
    one.line.come();
    until("nothing is left", || records(&host).is_empty());
}

#[test]
fn deleting_and_the_buttons_stop_the_others_too() {
    let (_, hand, one, other) = two();
    for text in ["关火", "收衣服"] {
        one.remind("十分钟后", text);
    }
    one.remind("每天晚上九点", "吃药");
    until("the other has them", || other.rows().len() == 3);
    pass(&hand, 10 * MINUTE);
    assert_eq!((one.says().len(), other.says().len()), (2, 2));
    // Those without an answer come first, and then the next one.
    let rows = one.rows();
    assert!(rows[0].contains("关火") && rows[1].contains("收衣服"));
    assert_eq!(rows[2], "吃药 | 每天 21:00 · 下次 今天 21:00");

    let press = |device: &Device, button: &nexus_module::Button| {
        let (command, arguments) = (&button.command, button.arguments.clone());
        device.modules().call(command, arguments, &[]).unwrap()
    };
    press(&one, &one.page().rows[0].buttons[0]);
    until("only one is left to say", || {
        other.says() == ["到点了，提醒你：收衣服。"]
    });
    let buttons = other.page().buttons;
    assert_eq!(press(&other, &buttons[1]), "好，五分钟后再叫你。");
    one.gets_quiet();
    pass(&hand, 5 * MINUTE);
    assert_eq!((one.says().len(), other.says().len()), (1, 1));
    press(&other, &other.page().buttons[0]);
    one.gets_quiet();
    assert_eq!(one.rows().len(), 1);
    assert!(one.page().buttons.is_empty());
}

#[test]
fn an_answer_counts_for_a_device_that_was_away() {
    let (_, hand, mut one, other) = two();
    one.remind("十分钟后", "关火");
    one.remind("每天早上十点", "吃药");
    until("the other has them", || other.rows().len() == 2);
    // It rings there without the Host.
    one.line.leave();
    pass(&hand, 10 * MINUTE);
    assert_eq!(one.says(), [STOVE]);
    assert_eq!(other.says(), [STOVE]);
    other.answer("知道了");
    assert_eq!(one.says(), [STOVE]);
    one.line.come();
    one.gets_quiet();
    pass(&hand, MINUTE);
    assert!(one.says().is_empty());

    // Its program does not even run, and it learns of the answer before it makes up for the reminder.
    one.stop();
    one.line.leave();
    pass(&hand, 49 * MINUTE);
    assert_eq!(other.says(), ["到点了，提醒你：吃药。"]);
    other.answer("知道了");
    pass(&hand, 5 * MINUTE);
    one.start();
    assert!(one.says().is_empty());
    one.line.come();
    until("it has learned", || {
        one.rows() == ["吃药 | 每天 10:00 · 下次 明天 10:00"]
    });
    pass(&hand, 30 * SECOND);
    assert!(one.says().is_empty());
    pass(&hand, 24 * HOUR - 5 * MINUTE - 30 * SECOND);
    assert_eq!(one.says(), ["到点了，提醒你：吃药。"]);
}

#[test]
fn what_is_set_changed_and_deleted_without_the_host_comes_later() {
    let (host, hand, one, other) = two();
    for text in ["关火", "收衣服"] {
        one.remind("两小时后", text);
    }
    until("the other has them", || other.rows().len() == 2);
    one.line.leave();
    one.remind("十分钟后", "开门");
    let change = json!({"id": 1, "when": "三小时后"});
    one.call("change", change, "三小时后");
    one.call("cancel", json!({"id": 2}), "");
    pass(&hand, 10 * MINUTE);
    assert_eq!(one.says(), ["到点了，提醒你：开门。"]);
    assert!(other.says().is_empty());
    assert_eq!(other.rows().len(), 2);
    one.line.come();
    until("the other has everything", || {
        let rows = other.rows();
        rows.len() == 2 && rows[0].contains("开门") && rows[1] == "关火 | 今天 12:00"
    });
    assert_eq!(other.says(), ["到点了，提醒你：开门。"]);
    assert_eq!(records(&host).len(), 3);
}

#[test]
fn a_program_that_starts_without_the_host_rings_in_time() {
    let (_, hand, mut one, _other) = two();
    one.remind("十分钟后", "关火");
    one.remind("二十分钟后", "开门");
    one.stop();
    one.line.leave();
    pass(&hand, 9 * MINUTE);
    one.start();
    assert_eq!(one.rows().len(), 2);
    assert!(one.says().is_empty());
    pass(&hand, MINUTE);
    assert_eq!(one.says(), [STOVE]);
    one.answer("知道了");

    // What was missed waits a moment for the Host, but not for ever.
    one.stop();
    pass(&hand, 15 * MINUTE);
    one.start();
    assert!(one.says().is_empty());
    pass(&hand, PATIENCE);
    let missed = "刚才错过了一个提醒，本来是今天上午九点二十分的：开门。";
    assert_eq!(one.says(), [missed]);
}

#[test]
fn of_two_changes_the_later_one_counts_everywhere() {
    // What the first and the second do while neither knows of the other, and what is left.
    type Do = fn(&Device);
    let later: Do = |device| {
        let change = json!({"id": 1, "when": "三小时后"});
        drop(device.call("change", change, "三小时后"));
    };
    let text: Do = |device| drop(device.call("change", json!({"id": 1, "text": "开门"}), ""));
    let delete: Do = |device| drop(device.call("cancel", json!({"id": 1}), ""));
    for (first, second, left) in [
        (later, text, Some("开门 | 今天 11:00")),
        (text, later, Some("关火 | 今天 12:02")),
        (delete, later, Some("关火 | 今天 12:02")),
        (later, delete, None),
    ] {
        // Either of them can be back first.
        for swapped in [false, true] {
            let (_, hand, one, other) = two();
            one.remind("两小时后", "关火");
            until("the other has it", || other.rows().len() == 1);
            for device in [&one, &other] {
                device.line.leave();
            }
            pass(&hand, MINUTE);
            first(&one);
            pass(&hand, MINUTE);
            second(&other);
            let back = if swapped {
                [&other, &one]
            } else {
                [&one, &other]
            };
            for device in back {
                device.line.come();
            }
            let left: Vec<_> = left.into_iter().collect();
            until("both are the same", || {
                one.rows() == left && other.rows() == left
            });
        }
    }
}

#[test]
fn a_clock_that_is_set_moves_only_what_was_set_there() {
    let folder = std::env::temp_dir().join(format!("nexus-reminders-set-{}", std::process::id()));
    /// Its hand can be set.
    struct Wrong(Hand, Arc<AtomicI64>);
    impl Clock for Wrong {
        fn now(&self) -> i64 {
            self.0.now() + self.1.load(Ordering::SeqCst)
        }
        fn ticks(&self) -> i64 {
            self.0.ticks()
        }
        fn local(&self, time: i64) -> NaiveDateTime {
            self.0.local(time)
        }
        fn time(&self, local: NaiveDateTime) -> i64 {
            self.0.time(local)
        }
    }
    let (hand, ahead) = (Hand::default(), Arc::new(AtomicI64::new(HOUR)));
    std::fs::create_dir_all(&folder).unwrap();
    let book = Book::with_clock(&folder, Box::new(Wrong(hand.clone(), ahead.clone()))).unwrap();
    let call = Call {
        command: "set".into(),
        arguments: json!({"when": "十分钟后", "text": "这里"}),
        said: vec!["十分钟后".into()],
    };
    book.call(&call).unwrap();
    let there = json!({"changed": NINE, "reminder": {"text": "那里", "when": {"after": NINE + 20 * MINUTE}}});
    let key = format!("{}x", record::PREFIX);
    book.hear(&Change::Put { key, value: there });
    // It was an hour ahead, and is right now.
    ahead.store(0, Ordering::SeqCst);
    let times: Vec<_> = book.planned(9).iter().map(|one| one.next_at).collect();
    assert_eq!(
        (times[0], times[3]),
        (NINE + 10 * MINUTE, NINE + 20 * MINUTE)
    );
    assert_eq!(book.unsent().len(), 1);
    std::fs::remove_dir_all(&folder).unwrap();
}
