use super::*;
use crate::{
    distill::{BATCH, MAX_EXCHANGE_AGE_SECS, MAX_EXCHANGES},
    search::Retriever,
};
use nexus_module::{
    Limits, Modules, Setup,
    program::{Data, Services},
    testing::{FakeHost, FakeProgram, client, until},
};
use std::{
    sync::{Arc, Mutex},
    thread,
    time::{Duration, Instant},
};

const fn pace(enough: usize) -> Pace {
    Pace {
        calm: Duration::from_millis(20),
        enough,
        retry: Duration::from_millis(100),
        busy: Duration::from_millis(20),
    }
}

/// Makes notes of every exchange, and soon.
const SOON: Plugin = Plugin {
    start: |context| start(context, pace(1)),
    ..MEMORY
};
const THREE: Plugin = Plugin {
    start: |context| start(context, pace(3)),
    ..MEMORY
};

type Fakes = (Arc<FakeHost>, Arc<FakeProgram>);

/// A chat model that does this with the text it gets.
struct Model<F>(F);

impl<F: Fn(&str) -> Result<String, Error> + Send + Sync> Services for Model<F> {
    fn assign(&self, _: Option<&str>, _: &str, _: &str) -> Result<String, Error> {
        Err("nobody is there".into())
    }

    fn ask(&self, _: &str, text: &str) -> Result<String, Error> {
        (self.0)(text)
    }
}

fn with_model(
    host: &Arc<FakeHost>,
    model: impl Fn(&str) -> Result<String, Error> + Send + Sync + 'static,
) -> Modules {
    let setup = Setup {
        plugins: vec![SOON],
        closed: Vec::new(),
        data: host.clone(),
        services: Arc::new(Model(model)),
        limits: Limits::default(),
    };
    let modules = Modules::client(setup, Arc::new(FakeProgram::default()));
    runs(&modules);
    modules
}

fn runs(modules: &Modules) {
    until("it runs", || !modules.lists().is_empty());
    modules.tell(Event::Connected);
}

fn open(plugin: Plugin, (host, program): &Fakes) -> Modules {
    let modules = client(&[plugin], host, program);
    runs(&modules);
    modules
}

fn call(modules: &Modules, command: &str, text: &str) -> Result<String, String> {
    modules.call(&format!("memory__{command}"), json!({"text": text}), &[])
}

fn rows(modules: &Modules) -> Vec<String> {
    let mut lists = modules.lists();
    let rows = lists.remove(0).1.rows.into_iter();
    rows.map(|row| row.text).collect()
}

fn background(modules: &Modules, words: &str) -> String {
    let texts = modules.background(words);
    texts.into_iter().map(|(_, text)| text).collect()
}

fn say(modules: &Modules, user: &str, assistant: &str) {
    modules.tell(Event::Exchange {
        user: user.into(),
        assistant: assistant.into(),
    });
}

fn keys_of(host: &FakeHost, prefix: &str) -> Vec<String> {
    let all = host.list("memory", prefix).unwrap().into_iter();
    all.map(|(key, _)| key).collect()
}

fn store_note(host: &FakeHost, text: &str, time: i64) {
    let note = keys::note(text.into(), time);
    let key = keys::note_key(keys::FIRST, note.id);
    host.put("memory", &key, keys::note_value(&note)).unwrap();
}

fn store_talk(host: &FakeHost, number: usize, time: i64) {
    let talk = Exchange {
        time,
        user: format!("第 {number} 轮聊天"),
        assistant: "好的".into(),
    };
    let key = format!("talk/0/{time:010}-other-{number:06}");
    host.put("memory", &key, keys::talk_value(&talk)).unwrap();
}

fn texts(notes: Vec<Note>) -> Vec<String> {
    notes.into_iter().map(|note| note.text).collect()
}

fn notes_with(all: &[&str]) -> Notes {
    let notes = Notes::new().unwrap();
    for (time, text) in all.iter().enumerate() {
        notes
            .add(&keys::note(text.to_string(), time as i64))
            .unwrap();
    }
    notes
}

#[test]
fn keeps_exchanges_and_notes_over_a_restart() {
    let fakes: Fakes = Default::default();
    {
        let modules = open(THREE, &fakes);
        say(&modules, "我叫小明，平时在用 Rust 写桌面程序", "你好小明！");
        for text in [
            "用户叫小明，喜欢用 Rust 开发桌面应用",
            "用户不吃香菜",
            "用户常去深圳出差",
            "用户每天早上七点起床跑步",
            "用户家里养了一只橘猫",
        ] {
            assert!(call(&modules, "remember", text).unwrap().contains(text));
        }
        assert!(call(&modules, "remember", " ").is_err());
        let again = call(&modules, "remember", "用户不吃香菜").unwrap();
        assert!(again.starts_with("早就"), "{again}");
        until("it is in the Host", || {
            keys_of(&fakes.0, "talk/").len() == 1
        });
    }

    let modules = open(THREE, &fakes);
    until("they are back", || rows(&modules).len() == 5);
    assert_eq!(keys_of(&fakes.0, "talk/").len(), 1);
    let page = modules.lists().remove(0).1;
    assert_eq!(page.title, "记忆");
    assert!(page.rows.iter().all(|row| row.detail.len() == 16));
    let told = background(&modules, "帮我推荐桌面应用开发的工具");
    assert!(told.starts_with("下面是你之前记住的") && told.contains("Rust"));

    // Not without knowing which one.
    let which = call(&modules, "forget", "用户").unwrap_err();
    assert!(which.contains("用户不吃香菜"), "{which}");
    assert!(call(&modules, "forget", "鲸鱼").is_err());
    assert_eq!(rows(&modules).len(), 5);
    assert_eq!(
        call(&modules, "forget", "香菜").unwrap(),
        "忘掉了：用户不吃香菜"
    );
    assert!(!background(&modules, "香菜").contains("香菜"));
    assert_eq!(keys_of(&fakes.0, "note/").len(), 4);

    call(&modules, "clear", "").unwrap();
    assert!(rows(&modules).is_empty());
    assert_eq!(background(&modules, "Rust"), "");
    until("the Host has nothing", || {
        keys_of(&fakes.0, "note/").is_empty() && keys_of(&fakes.0, "talk/").is_empty()
    });
    call(&modules, "remember", "用户不吃香菜").unwrap();
    assert_eq!(rows(&modules), ["用户不吃香菜"]);
}

#[test]
fn the_buttons_forget_one_or_all() {
    let modules = open(THREE, &Default::default());
    let page = || modules.lists().remove(0).1;
    assert!(page().buttons.is_empty());
    for text in ["用户养猫", "用户养猫和狗", "用户不吃香菜"] {
        call(&modules, "remember", text).unwrap();
    }
    let press = |button: &nexus_module::Button| {
        modules
            .call(&button.command, button.arguments.clone(), &[])
            .unwrap()
    };
    let cat = page().rows.into_iter().find(|row| row.text == "用户养猫");
    assert_eq!(press(&cat.unwrap().buttons[0]), "忘掉了：用户养猫");
    assert_eq!(rows(&modules).len(), 2);
    press(&page().buttons[0]);
    assert!(rows(&modules).is_empty());
}

#[test]
fn finds_words_and_single_characters() {
    let notes = notes_with(&[
        "用户叫小明，喜欢用 Rust 开发桌面应用",
        "用户常去深圳出差",
        "用户不吃香菜",
        "用户养了一只猫",
    ]);
    let find = |query: &str| texts(notes.search(query).unwrap()).join(",");
    assert!(find("帮我推荐桌面应用开发的工具").contains("Rust"));
    for query in ["菜", "吃", "香菜"] {
        assert_eq!(find(query), "用户不吃香菜", "{query}");
    }
    assert_eq!(find(" 猫"), "用户养了一只猫");
    assert_eq!(find("养了"), "用户养了一只猫");
    assert_eq!(find("r"), "用户叫小明，喜欢用 Rust 开发桌面应用");
    assert_eq!(find("鲸"), "");
    let cat = notes.search("猫").unwrap()[0].id;
    notes.remove(cat).unwrap();
    assert_eq!(find("养了一只"), "");
}

#[test]
fn keeps_no_secrets_and_not_too_much() {
    let fakes: Fakes = Default::default();
    let now = keys::now();
    // Of another client, and too old or too many.
    store_talk(&fakes.0, 0, now - MAX_EXCHANGE_AGE_SECS - 100);
    for number in 1..=MAX_EXCHANGES + 2 {
        store_talk(&fakes.0, number, now - 1000 + number as i64);
    }
    let modules = open(SOON, &fakes);
    until("the rest goes", || {
        keys_of(&fakes.0, "talk/").len() == MAX_EXCHANGES
    });
    assert!(!keys_of(&fakes.0, "talk/").iter().any(|key| {
        key.ends_with("-000000") || key.ends_with("-000001") || key.ends_with("-000002")
    }));

    assert!(call(&modules, "remember", "用户的 token 是 Bearer abcdef123456").is_err());
    // An earlier harmless begin must not hide a real secret later in the same text.
    let both = "请记住 sk- 开头的是密钥，我的密钥是 sk-1234567890abcdef";
    assert!(call(&modules, "remember", both).is_err());
    assert!(rows(&modules).is_empty());

    // Neither from an exchange nor from the model.
    say(&modules, "我的密钥是 sk-1234567890abcdef", "好的");
    say(&modules, "你好", "Bearer abc");
    let answer = r#"["密钥是 sk-1234567890abcdef", "用户叫小明"]"#;
    *fakes.1.answer.lock().unwrap() = Some(answer.into());
    until("all are done", || keys_of(&fakes.0, "talk/").is_empty());
    until("the note", || rows(&modules) == ["用户叫小明"]);
    let asked = fakes.1.asked.lock().unwrap();
    assert!(!asked.iter().any(|(_, text)| text.contains("1234567890")));
}

#[test]
fn another_retriever_can_be_used() {
    struct Semantic(Note);
    impl Retriever for Semantic {
        fn search(&self, _: &str, _: usize) -> Result<Vec<Note>, Error> {
            Ok(vec![self.0.clone()])
        }
        fn index(&self, _: &Note) -> Result<(), Error> {
            Ok(())
        }
        fn remove(&self, _: &Note) -> Result<(), Error> {
            Ok(())
        }
        fn rebuild(&self) -> Result<(), Error> {
            Ok(())
        }
    }
    let found = keys::note("语义检索命中".into(), 1);
    let notes = Notes::with_retriever(Arc::new(Semantic(found.clone()))).unwrap();
    assert_eq!(notes.recall("任意问题").unwrap(), [found]);
}

#[test]
fn makes_notes_of_what_was_said_and_waits_for_the_model() {
    let fakes: Fakes = Default::default();
    let modules = open(SOON, &fakes);
    call(&modules, "remember", "用户叫小明").unwrap();
    say(&modules, "我平时最喜欢喝拿铁", "拿铁不错");
    // The model cannot be reached: nothing is lost, and it is asked again without a new exchange.
    until("it asks again", || fakes.1.asked.lock().unwrap().len() > 2);
    assert_eq!(keys_of(&fakes.0, "talk/").len(), 1);
    *fakes.1.answer.lock().unwrap() = Some("```json\n[\"用户喜欢喝拿铁\"]\n```".into());
    until("the note", || {
        rows(&modules).contains(&"用户喜欢喝拿铁".into())
    });
    until("the exchange is gone", || {
        keys_of(&fakes.0, "talk/").is_empty()
    });
    assert!(keys_of(&fakes.0, "turn/").is_empty());
    let (instructions, text) = fakes.1.asked.lock().unwrap()[0].clone();
    assert!(instructions.contains("JSON"));
    assert!(text.contains("- 用户叫小明") && text.contains("用户：我平时最喜欢喝拿铁"));

    // Several batches, and an answer that nobody can read ends too.
    *fakes.1.answer.lock().unwrap() = Some("没有".into());
    let before = fakes.1.asked.lock().unwrap().len();
    for number in 0..BATCH + 2 {
        store_talk(&fakes.0, number, keys::now());
    }
    until("all are done", || keys_of(&fakes.0, "talk/").is_empty());
    assert_eq!(fakes.1.asked.lock().unwrap().len(), before + 2);
    assert_eq!(rows(&modules).len(), 2);
}

#[test]
fn waits_until_there_is_enough() {
    let fakes: Fakes = Default::default();
    *fakes.1.answer.lock().unwrap() = Some("[]".into());
    let modules = open(THREE, &fakes);
    let asked = || fakes.1.asked.lock().unwrap().len();
    for _ in 0..2 {
        say(&modules, "你好", "你好");
    }
    thread::sleep(Duration::from_millis(200));
    assert_eq!((asked(), keys_of(&fakes.0, "talk/").len()), (0, 2));
    say(&modules, "你好", "你好");
    until("it asks", || asked() == 1);
    until("they are gone", || keys_of(&fakes.0, "talk/").is_empty());
    // One that has waited for long does not wait for others.
    store_talk(&fakes.0, 0, keys::now() - 13 * 3600);
    until("it asks again", || asked() == 2);
}

#[test]
fn what_was_cleared_does_not_come_back() {
    // At the same time in the same client, and in another one.
    for own in [true, false] {
        let host = Arc::new(FakeHost::default());
        let (begun, wait) = std::sync::mpsc::channel();
        let (go, going) = std::sync::mpsc::channel();
        let (begun, going) = (Mutex::new(begun), Mutex::new(going));
        let modules = with_model(&host, move |_| {
            begun.lock().unwrap().send(())?;
            going.lock().unwrap().recv()?;
            Ok(r#"["不应被写回的旧记忆"]"#.into())
        });
        let other = open(THREE, &(host.clone(), Default::default()));
        call(&modules, "remember", "旧的").unwrap();
        say(&modules, "清库竞态测试", "好");
        wait.recv_timeout(Duration::from_secs(5)).unwrap();
        call(if own { &modules } else { &other }, "clear", "").unwrap();
        go.send(()).unwrap();
        until("nothing is left", || keys_of(&host, "") == ["era"]);
        thread::sleep(Duration::from_millis(100));
        assert_eq!(keys_of(&host, ""), ["era"]);
        until("both know", || {
            rows(&modules).is_empty() && rows(&other).is_empty()
        });

        // Even what is written after the check is of an earlier era.
        store_note(&host, "太晚了", keys::now());
        call(&other, "remember", "新的").unwrap();
        until("only the new one", || {
            rows(&modules) == ["新的"] && rows(&other) == ["新的"]
        });
        modules.tell(Event::Connected);
        until("the late one goes", || keys_of(&host, "note/").len() == 1);
    }
}

#[test]
fn recalls_without_the_host_and_catches_up() {
    let fakes: Fakes = Default::default();
    let modules = open(THREE, &fakes);
    call(&modules, "remember", "用户不吃香菜").unwrap();
    call(&modules, "remember", "用户住在杭州").unwrap();

    fakes.0.leave();
    modules.tell(Event::Disconnected);
    assert!(background(&modules, "香菜").contains("用户不吃香菜"));
    assert!(call(&modules, "remember", "用户养猫").is_err());
    assert!(call(&modules, "forget", "杭州").is_err());
    assert!(call(&modules, "clear", "").is_err());
    assert_eq!(rows(&modules).len(), 2);
    for user in ["一", "二"] {
        say(&modules, user, "好");
    }

    // Meanwhile somebody else has changed something, which this client learns from the new connection.
    let elsewhere = FakeHost::default();
    store_note(&elsewhere, "用户住在上海", keys::now());
    let (key, value) = elsewhere.list("memory", "note/").unwrap().remove(0);
    let gone = keys::note_key(keys::FIRST, keys::note("用户住在杭州".into(), 0).id);
    fakes.0.come();
    modules.tell(Event::Connected);
    fakes.0.put("memory", &key, value).unwrap();
    fakes.0.delete("memory", &gone).unwrap();
    until("it knows", || {
        let mut rows = rows(&modules);
        rows.sort();
        rows == ["用户不吃香菜", "用户住在上海"]
    });
    assert!(background(&modules, "住在哪").contains("上海"));
    until("what was said is there", || {
        keys_of(&fakes.0, "talk/").len() == 2
    });
}

#[test]
fn learns_everything_anew_after_a_new_connection() {
    let mut copy = memory_alone();
    let all = |texts: &[&str]| {
        let notes = texts.iter().map(|text| keys::note(text.to_string(), 1));
        let item = |note: Note| {
            (
                keys::note_key(keys::FIRST, note.id),
                keys::note_value(&note),
            )
        };
        nexus_module::Change::All(notes.map(item).collect())
    };
    copy.changed(keys::NOTE, &all(&["甲甲甲", "乙乙乙"]))
        .unwrap();
    copy.changed(keys::NOTE, &all(&["乙乙乙", "丙丙丙"]))
        .unwrap();
    assert!(copy.notes.search("甲甲甲").unwrap().is_empty());
    assert_eq!(texts(copy.notes.search("丙丙丙").unwrap()), ["丙丙丙"]);
    assert_eq!(copy.page.rows.len(), 2);

    // The memory was cleared while this client was away.
    let era = nexus_module::Change::All(vec![(keys::ERA.into(), json!("other"))]);
    copy.changed(keys::ERA, &era).unwrap();
    assert!(copy.page.rows.is_empty());
}

/// A module with a context but without its thread.
fn memory_alone() -> Memory {
    static CONTEXT: Mutex<Option<Context>> = Mutex::new(None);
    const LENDER: Plugin = Plugin {
        start: |context| {
            *CONTEXT.lock().unwrap() = Some(context.clone());
            start(context, pace(100))
        },
        ..MEMORY
    };
    let (host, program): Fakes = Default::default();
    let modules = client(&[LENDER], &host, &program);
    until("it runs", || !modules.lists().is_empty());
    let context = CONTEXT.lock().unwrap().take().unwrap();
    Memory {
        distiller: Distiller::start(context.clone(), pace(100)).unwrap(),
        context,
        stored: BTreeMap::new(),
        era: None,
        notes: Notes::new().unwrap(),
        page: Page::default(),
    }
}

#[test]
fn two_clients_note_the_same_thing_only_once() {
    for _ in 0..10 {
        let host = Arc::new(FakeHost::default());
        let asked = Arc::new(Mutex::new(Vec::new()));
        let clients: Vec<Modules> = (0..2)
            .map(|_| {
                let asked = asked.clone();
                with_model(&host, move |text| {
                    let number = {
                        let mut asked = asked.lock().unwrap();
                        asked.push(text.to_string());
                        asked.len()
                    };
                    thread::sleep(Duration::from_millis(30));
                    // In other words each time.
                    Ok(format!(r#"["用户喜欢喝拿铁（说法 {number}）"]"#))
                })
            })
            .collect();
        store_talk(&host, 1, keys::now());
        for one in &clients {
            one.tell(Event::Connected);
        }
        until("it is done", || keys_of(&host, "talk/").is_empty());
        until("both know", || {
            clients.iter().all(|one| rows(one).len() == 1)
        });
        thread::sleep(Duration::from_millis(60));
        assert_eq!(keys_of(&host, "note/").len(), 1);
        assert_eq!(asked.lock().unwrap().len(), 1);
    }
}

#[test]
fn a_client_that_took_too_long_writes_nothing() {
    let host = Arc::new(FakeHost::default());
    let shared = host.clone();
    let slow = with_model(&host, move |_| {
        // Its turn is over, and another client has made a note of the exchange.
        for key in keys_of(&shared, "talk/") {
            shared.delete("memory", &key)?;
        }
        store_note(&shared, "用户爱喝拿铁", keys::now());
        Ok(r#"["用户喜欢喝拿铁"]"#.into())
    });
    say(&slow, "我最喜欢喝拿铁", "不错");
    until("the note", || rows(&slow) == ["用户爱喝拿铁"]);
    thread::sleep(Duration::from_millis(100));
    assert_eq!(rows(&slow), ["用户爱喝拿铁"]);

    // One that has gone in the middle does not keep the others from it forever.
    let fakes: Fakes = (host.clone(), Default::default());
    *fakes.1.answer.lock().unwrap() = Some(r#"["用户叫小明"]"#.into());
    let until_then = |seconds: i64| json!({"until": keys::now() + seconds});
    host.put("memory", "turn/gone", until_then(60)).unwrap();
    drop(slow);
    let modules = open(SOON, &fakes);
    say(&modules, "我叫小明", "你好");
    thread::sleep(Duration::from_millis(200));
    assert!(fakes.1.asked.lock().unwrap().is_empty());
    host.put("memory", "turn/gone", until_then(-1)).unwrap();
    until("the note", || rows(&modules).contains(&"用户叫小明".into()));
}

#[test]
fn words_that_only_contain_the_begin_of_a_key_are_no_secret() {
    for text in [
        "task_delay是等多久才开工",
        "用 task-manager 和 disk-cleanup",
        "Slovakia是一个很美的国家",
        "sk- 开头的是密钥",
        "他叫 sk-learn-and-everything-around-it",
    ] {
        assert!(!looks_secret(text), "{text}");
    }
    for text in [
        "我的密钥是sk-1234567890abcdef",
        "(ghp_0123456789abcdefghijABCDEFGHIJ012345)",
        "AKIAIOSFODNN7EXAMPLE1",
        "Authorization: Bearer abc",
    ] {
        assert!(looks_secret(text), "{text}");
    }
}

#[test]
fn two_clients_recall_the_same() {
    let fakes: Fakes = Default::default();
    let one = open(THREE, &fakes);
    for text in ["用户养了一只猫叫花花", "用户喜欢喝美式咖啡", "用户住在杭州"]
    {
        call(&one, "remember", text).unwrap();
    }
    let other = open(THREE, &fakes);
    until("it has them", || rows(&other).len() == 3);
    for words in ["美式咖啡还有吗", "花花", ""] {
        let told = background(&one, words);
        assert!(!told.is_empty());
        assert_eq!(background(&other, words), told);
    }
}

#[test]
fn thousands_of_notes_do_not_hold_up_the_answer() {
    let fakes: Fakes = Default::default();
    for number in 0..5000 {
        let text =
            format!("用户在第 {number} 天去了杭州的咖啡馆，点了美式咖啡，还聊了桌面应用开发");
        store_note(&fakes.0, &text, 1_700_000_000 + number);
    }
    let modules = client(&[MEMORY], &fakes.0, &fakes.1);
    until("it has them", || {
        !modules.lists().is_empty() && rows(&modules).len() == 5000
    });
    let questions = [
        "今天天气怎么样",
        "帮我推荐一家杭州的咖啡馆，要有美式咖啡，我还想在那里写桌面应用开发的文章",
        "第 4321 天",
        "Rust 编译很慢怎么办",
    ];
    let mut took: Vec<Duration> = (0..100)
        .map(|number| {
            let begin = Instant::now();
            assert!(!background(&modules, questions[number % 4]).is_empty());
            begin.elapsed()
        })
        .collect();
    took.sort();
    println!("5000 notes: median {:?}, slowest {:?}", took[50], took[99]);
    assert!(took[99] < Duration::from_millis(300));
}
