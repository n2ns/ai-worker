//! Reminders from the first word to the last ring, with a clock that the test moves.

use chrono::{DateTime, Duration, NaiveDate, NaiveDateTime};
use nexus_module::Call;
use nexus_module_reminders::{Book, Clock, Trigger};
use serde_json::{Value, json};
use std::{
    fs,
    path::PathBuf,
    sync::{Arc, Mutex},
};

const SECOND: i64 = 1000;
const MINUTE: i64 = 60 * SECOND;
const HOUR: i64 = 60 * MINUTE;

struct Hands {
    now: i64,
    ticks: i64,
    /// How far the clock on the wall is ahead.
    zone: i64,
    /// When the clock on the wall goes back by an hour.
    autumn: i64,
}

#[derive(Clone)]
struct Fake(Arc<Mutex<Hands>>);

impl Clock for Fake {
    fn now(&self) -> i64 {
        self.0.lock().unwrap().now
    }
    fn ticks(&self) -> i64 {
        self.0.lock().unwrap().ticks
    }
    fn local(&self, time: i64) -> NaiveDateTime {
        let hands = self.0.lock().unwrap();
        let zone = hands.zone - if time >= hands.autumn { HOUR } else { 0 };
        DateTime::from_timestamp_millis(time + zone)
            .unwrap()
            .naive_utc()
    }
    fn time(&self, local: NaiveDateTime) -> i64 {
        // The first of two, as the real clock does.
        let hands = self.0.lock().unwrap();
        let first = local.and_utc().timestamp_millis() - hands.zone;
        first + if first >= hands.autumn { HOUR } else { 0 }
    }
}

struct Test {
    clock: Fake,
    book: Book,
    folder: PathBuf,
}

impl Test {
    /// It is nine in the morning.
    fn new(name: &str) -> Self {
        let name = format!("nexus-reminders-{name}-{}", std::process::id());
        let folder = std::env::temp_dir().join(name);
        let _ = fs::remove_dir_all(&folder);
        let zone = 8 * HOUR;
        let now = NaiveDate::from_ymd_opt(2026, 12, 27).unwrap();
        let now = now.and_hms_opt(9, 0, 0).unwrap().and_utc();
        let clock = Fake(Arc::new(Mutex::new(Hands {
            now: now.timestamp_millis() - zone,
            ticks: 0,
            zone,
            autumn: i64::MAX,
        })));
        let book = Book::with_clock(&folder, Box::new(clock.clone())).unwrap();
        Self {
            clock,
            book,
            folder,
        }
    }

    /// The program ends, and starts again after this time.
    fn restart(&mut self, after: i64) {
        self.pass(after);
        self.book = Book::with_clock(&self.folder, Box::new(self.clock.clone())).unwrap();
    }

    fn pass(&self, time: i64) {
        let mut hands = self.clock.0.lock().unwrap();
        hands.now += time;
        hands.ticks += time;
    }

    /// Somebody sets the clock of the system.
    fn set_clock(&self, by: i64) {
        self.clock.0.lock().unwrap().now += by;
    }

    fn travel(&self, by: i64) {
        self.clock.0.lock().unwrap().zone += by;
    }

    fn call(&self, name: &str, arguments: Value, said: &str) -> Result<String, String> {
        let call = Call {
            command: name.into(),
            arguments,
            said: vec![said.into()],
        };
        self.book.call(&call)
    }

    /// The user says this, and it is a phrase or goes to the chat model.
    fn answer(&self, words: &str) -> Option<String> {
        let mut commands = self.book.commands().into_iter();
        let command = commands.find(|command| command.is_meant_by(words))?;
        Some(self.call(&command.name, json!({}), words).unwrap())
    }

    /// The model passes on the time exactly as the user has said it.
    fn remind(&self, when: &str, text: &str) -> String {
        let arguments = json!({"when": when, "text": text});
        self.call("set", arguments, when).unwrap()
    }

    fn ring(&self) -> Option<String> {
        let due = self.book.due().is_some_and(|due| due <= self.clock.now());
        let ring = self.book.ring().map(|ring| {
            let spoken = ring.spoken.into_iter().map(|it| it.text);
            spoken.collect::<Vec<_>>().join("还有，")
        });
        assert_eq!(due, ring.is_some());
        ring
    }
}

impl Drop for Test {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.folder);
    }
}

#[test]
fn rings_three_times_a_minute_apart_unless_somebody_answers() {
    let test = Test::new("rings");
    assert_eq!(test.book.due(), None);
    let words = test.remind("十分钟后", "关火");
    assert_eq!(
        words,
        "好，十分钟后，也就是今天上午九点十分，提醒你：关火。"
    );
    test.pass(10 * MINUTE - 1);
    assert_eq!(test.ring(), None);
    test.pass(1);
    assert_eq!(test.ring().unwrap(), "到点了，提醒你：关火。");
    assert_eq!(test.ring(), None);
    assert_eq!(test.book.unanswered(), ["关火"]);
    for _ in 0..2 {
        test.pass(MINUTE - 1);
        assert_eq!(test.ring(), None);
        test.pass(1);
        assert_eq!(test.ring().unwrap(), "再提醒你一次：关火。");
    }
    test.pass(MINUTE);
    assert_eq!(test.ring(), None);
    // The window goes on showing it.
    assert_eq!(test.book.unanswered(), ["关火"]);
    test.book.settle().unwrap();
    assert!(test.book.list().is_empty());
}

#[test]
fn an_answer_ends_it_or_puts_it_off() {
    let test = Test::new("answers");
    test.remind("十分钟后", "");
    assert_eq!(test.answer("知道了"), None);
    test.pass(10 * MINUTE);
    test.ring().unwrap();
    assert_eq!(test.answer("今天天气怎么样"), None);
    let reply = test.answer("过五分钟再叫我").unwrap();
    assert_eq!(reply, "好，五分钟后再叫你。");
    assert!(test.book.unanswered().is_empty());
    test.pass(5 * MINUTE - 1);
    assert_eq!(test.ring(), None);
    test.pass(1);
    assert_eq!(test.ring().unwrap(), "到点了，你让我这时候叫你。");
    assert!(test.answer("好的，知道了").is_some());
    assert!(test.book.list().is_empty());
}

#[test]
fn what_he_rang_for_long_ago_takes_no_answer() {
    let test = Test::new("late-answer");
    test.remind("十分钟后", "关火");
    test.pass(10 * MINUTE);
    test.ring().unwrap();
    test.pass(3 * MINUTE);
    assert_eq!(test.answer("知道了"), None);
}

#[test]
fn a_daily_one_comes_back_the_next_day() {
    let mut test = Test::new("daily");
    test.remind("每天早上十点", "吃药");
    test.pass(HOUR);
    test.ring().unwrap();
    test.answer("知道了").unwrap();
    assert_eq!(test.ring(), None);
    test.restart(24 * HOUR);
    assert_eq!(test.ring().unwrap(), "到点了，提醒你：吃药。");
    // Nobody answers, but the next day is not only another repetition.
    for _ in 0..2 {
        test.pass(MINUTE);
        test.ring().unwrap();
    }
    test.pass(24 * HOUR - 2 * MINUTE);
    assert_eq!(test.ring().unwrap(), "到点了，提醒你：吃药。");
}

#[test]
fn makes_up_once_for_what_was_missed() {
    let mut test = Test::new("missed");
    test.remind("今天上午十点", "开会");
    test.remind("每天早上十点半", "吃药");
    test.restart(3 * 24 * HOUR);
    let words = test.ring().unwrap();
    assert_eq!(
        words,
        "刚才错过了一个提醒，本来是12月27号上午十点的：开会。还有，刚才错过了一个提醒，本来是12月27号上午十点半的：吃药。"
            .replace("12月27号", "十二月二十七号")
    );
    test.pass(MINUTE);
    assert_eq!(test.ring(), None);
    // The daily one is due at its usual time again.
    test.book.settle().unwrap();
    test.pass(HOUR + 29 * MINUTE);
    assert_eq!(test.ring().unwrap(), "到点了，提醒你：吃药。");
}

#[test]
fn waiting_for_the_end_of_a_sentence_is_not_missing_it() {
    let test = Test::new("waits");
    test.remind("十分钟后", "关火");
    test.pass(10 * MINUTE);
    assert_eq!(test.book.due(), Some(test.clock.now()));
    test.pass(2 * MINUTE);
    assert_eq!(test.ring().unwrap(), "到点了，提醒你：关火。");
}

#[test]
fn ten_minutes_stay_ten_minutes_when_the_clock_is_set() {
    for by in [-3 * HOUR, 3 * HOUR] {
        let test = Test::new(&format!("clock{by}"));
        test.remind("十分钟后", "关火");
        test.pass(4 * MINUTE);
        test.set_clock(by);
        assert_eq!(test.ring(), None);
        test.pass(6 * MINUTE - 1);
        assert_eq!(test.ring(), None);
        test.pass(1);
        assert_eq!(test.ring().unwrap(), "到点了，提醒你：关火。");
    }
}

#[test]
fn a_time_of_day_follows_the_clock_on_the_wall() {
    let test = Test::new("zones");
    test.remind("每天中午十二点", "吃饭");
    // One hour to the east, noon comes one hour sooner.
    test.travel(HOUR);
    test.pass(2 * HOUR - 1);
    assert_eq!(test.ring(), None);
    test.pass(1);
    assert!(test.ring().is_some());
    test.book.settle().unwrap();
    // Back again it is eleven, and he has already rung for today.
    test.travel(-HOUR);
    test.pass(HOUR);
    assert_eq!(test.ring(), None);
    test.pass(24 * HOUR);
    assert!(test.ring().is_some());
    test.book.settle().unwrap();
    // A clock that was a month ahead does not silence him for a month.
    test.set_clock(-30 * 24 * HOUR);
    assert_eq!(test.ring(), None);
    test.pass(24 * HOUR);
    assert!(test.ring().is_some());
}

#[test]
fn lists_changes_and_cancels() {
    let test = Test::new("changes");
    assert_eq!(test.call("list", json!({}), "").unwrap(), "现在没有提醒。");
    test.remind("明天早上八点", "开会");
    test.remind("每天晚上九点", "吃药");
    let list = test.call("list", json!({}), "").unwrap();
    assert_eq!(
        list,
        "现在有两个提醒。每天晚上九点，吃药；明天早上八点，开会。"
    );
    // The day stays, unless the user names another one.
    for when in ["上午十点", "明天上午十点"] {
        let words = test.call("change", json!({"id": 1, "when": when}), "改成上午十点");
        assert_eq!(words.unwrap(), "好，改了，明天上午十点提醒你：开会。");
    }
    let arguments = json!({"id": 1, "when": "后天上午十点"});
    let words = test.call("change", arguments, "改成上午十点");
    assert_eq!(words.unwrap_err(), "你说的是哪一天？");
    let arguments = json!({"id": 1, "when": "明天上午九点半"});
    let words = test.call("change", arguments, "改成明天上午九点半");
    assert_eq!(words.unwrap(), "好，改了，明天上午九点半提醒你：开会。");
    // A daily one stays one, unless the user names a day.
    let arguments = json!({"id": "2", "when": "晚上十点"});
    let words = test.call("change", arguments, "改到晚上十点");
    assert_eq!(words.unwrap(), "好，改了，每天晚上十点提醒你：吃药。");
    let arguments = json!({"id": 2, "when": "明天晚上八点"});
    assert!(test.call("change", arguments, "明天晚上八点").is_err());
    let words = test.call("cancel", json!({"id": 1}), "").unwrap();
    assert_eq!(words, "好，取消了：明天上午九点半，开会。");
    assert!(test.call("cancel", json!({"id": 1}), "").is_err());
    assert_eq!(test.book.list().len(), 1);
    // Numbers are not used twice.
    test.remind("十分钟后", "");
    assert!(test.book.list().iter().any(|row| row.id == 3));
    assert!(test.call("run_task", json!({}), "").is_err());
}

#[test]
fn putting_off_a_daily_one_keeps_its_time() {
    let test = Test::new("later");
    test.remind("每天早上十点", "吃药");
    test.pass(HOUR);
    test.ring().unwrap();
    let arguments = json!({"id": 1, "when": "二十分钟后"});
    test.call("change", arguments, "二十分钟后再说").unwrap();
    test.pass(20 * MINUTE);
    test.ring().unwrap();
    test.book.settle().unwrap();
    test.pass(24 * HOUR - 20 * MINUTE);
    assert!(test.ring().is_some());
}

#[test]
fn puts_a_broken_copy_aside_and_refuses_what_it_cannot_save() {
    let mut test = Test::new("broken");
    test.remind("十分钟后", "关火");
    let file = test.folder.join("reminders.json");
    fs::write(&file, "{\"private\"").unwrap();
    test.restart(0);
    assert!(test.book.list().is_empty());
    let aside = fs::read_to_string(test.folder.join("reminders.broken.json"));
    assert_eq!(aside.unwrap(), "{\"private\"");
    test.remind("十分钟后", "关火");
    // A directory in place of the file, which cannot be replaced.
    fs::remove_file(&file).unwrap();
    fs::create_dir_all(file.join("full")).unwrap();
    let result = test.call("set", json!({"when": "五分钟后"}), "五分钟后");
    assert!(result.unwrap_err().contains("没存上"));
    assert_eq!(test.book.list().len(), 1);
}

#[test]
fn whoever_opens_the_same_directory_gets_the_same_book() {
    let folder = std::env::temp_dir().join(format!("nexus-reminders-same-{}", std::process::id()));
    let (one, other) = (Book::open(&folder).unwrap(), Book::open(&folder).unwrap());
    let call = Call {
        command: "set".into(),
        arguments: json!({"when": "十分钟后", "text": "关火"}),
        said: vec!["十分钟后".into()],
    };
    one.call(&call).unwrap();
    assert_eq!(other.list().len(), 1);
    drop((one, other));
    assert_eq!(Book::open(&folder).unwrap().list().len(), 1);
    fs::remove_dir_all(&folder).unwrap();
}

#[test]
fn plans_ahead_and_takes_answers_to_what_the_system_has_shown() {
    let test = Test::new("planned");
    test.remind("十分钟后", "关火");
    test.remind("每天早上十点", "吃药");
    test.remind("每周二和周四上午十点", "健身");
    let start = test.clock.now();
    let at = |minutes| start + minutes * MINUTE;
    let plan = test.book.planned(64);
    let times: Vec<_> = plan.iter().map(|one| (one.id, one.next_at)).collect();
    let (daily, tuesday) = (at(60), at(60) + 2 * 24 * HOUR);
    let first = [(1, at(10)), (1, at(11)), (1, at(12)), (2, daily)];
    assert_eq!(times[..4], first);
    assert_eq!(times[4..], [(3, tuesday), (3, tuesday + 2 * 24 * HOUR)]);
    assert_eq!(plan[0].trigger, Trigger::Once { at: at(10) });
    let (hour, minute) = (10, 0);
    assert_eq!(plan[3].trigger, Trigger::Daily { hour, minute });
    let weekday = 3;
    let weekly = Trigger::Weekly {
        weekday,
        hour,
        minute,
    };
    assert_eq!(plan[4].trigger, weekly);
    assert_eq!(test.book.planned(2).len(), 2);
    assert_eq!(test.book.due(), Some(at(10)));

    // The system has shown it, and the program has not run.
    test.pass(10 * MINUTE);
    test.book.snooze_id(Some(1), 5 * MINUTE).unwrap();
    assert_eq!(test.book.due(), Some(at(15)));
    test.pass(5 * MINUTE);
    test.book.settle_id(Some(1)).unwrap();
    assert!(test.book.list().iter().all(|row| row.id != 1));
    // A little early, and then not once more today.
    test.pass(45 * MINUTE - SECOND);
    test.book.settle_id(Some(2)).unwrap();
    test.pass(2 * SECOND);
    assert_eq!(test.ring(), None);
    test.pass(24 * HOUR);
    assert_eq!(test.ring().unwrap(), "到点了，提醒你：吃药。");
}

#[test]
fn the_real_clock_agrees_with_itself() {
    let clock = nexus_module_reminders::System;
    let (now, ticks) = (clock.now(), clock.ticks());
    assert_eq!(clock.time(clock.local(now)), now);
    std::thread::sleep(std::time::Duration::from_millis(30));
    assert!(clock.ticks() - ticks >= 29);
    let tomorrow = clock.local(now) + Duration::days(1);
    assert!((clock.time(tomorrow) - now - 24 * HOUR).abs() <= HOUR);
}

#[test]
fn an_hour_that_comes_twice_does_not_ring_on_and_on() {
    let test = Test::new("autumn");
    test.remind("每天中午十二点", "吃饭");
    // At 12:30 it is 11:30 again, and the computer sleeps from nine until 11:40.
    let nine = test.clock.now();
    test.clock.0.lock().unwrap().autumn = nine + 3 * HOUR + 30 * MINUTE;
    test.pass(3 * HOUR + 40 * MINUTE);
    assert!(test.ring().is_some());
    test.pass(SECOND);
    assert_eq!(test.ring(), None);
    test.book.settle().unwrap();
    test.pass(20 * MINUTE);
    assert_eq!(test.ring(), None);
    test.pass(24 * HOUR - SECOND);
    assert!(test.ring().is_some());
}

#[test]
fn putting_off_counts_from_the_time_it_had() {
    let test = Test::new("shift");
    test.remind("下午三点", "开会");
    for (when, time) in [("推迟半小时", "三点半"), ("提前一个小时", "两点半")] {
        let words = test.call("change", json!({"id": 1, "when": when}), when);
        let words = words.unwrap();
        assert!(
            words.contains(&format!("下午{time}提醒你：开会")),
            "{words}"
        );
    }
    // The model has turned it into a time from now on.
    let arguments = json!({"id": 1, "when": "半小时后"});
    let words = test.call("change", arguments, "把开会那个推迟半小时");
    assert!(words.unwrap().contains("下午三点提醒你"));
    for said in ["推半小时", "再往后推个半小时", "顺延半小时", "延半小时"] {
        let arguments = json!({"id": 1, "when": "半小时后"});
        test.call("change", arguments, said).unwrap();
    }
    let arguments = json!({"id": 1, "when": "提前两小时"});
    let words = test.call("change", arguments, "提前两小时");
    assert!(words.unwrap().contains("下午三点提醒你"));
    // Before now makes no sense, and a new one has no time that could be shifted.
    let arguments = json!({"id": 1, "when": "提前七个小时"});
    let words = test.call("change", arguments, "提前七个小时");
    assert!(words.is_err());
    let words = test.call("set", json!({"when": "推迟半小时"}), "推迟半小时");
    assert!(words.is_err());
    // After it has rung, only from now on.
    test.pass(6 * HOUR);
    test.ring().unwrap();
    test.pass(30 * SECOND);
    let arguments = json!({"id": 1, "when": "推迟十分钟"});
    test.call("change", arguments, "推迟十分钟").unwrap();
    test.pass(10 * MINUTE - 1);
    assert_eq!(test.ring(), None);
    test.pass(1);
    assert!(test.ring().is_some());
    test.call("dismiss", json!({}), "知道啦").unwrap();
    assert!(test.book.list().is_empty());
}

#[test]
fn midnight_belongs_to_the_evening_before() {
    let test = Test::new("midnight");
    for (when, new, time) in [
        ("今晚十二点", "晚上十一点", "今天晚上十一点"),
        ("今天半夜一点", "晚上十一点", "今天晚上十一点"),
        ("明天晚上十二点", "晚上十一点", "明天晚上十一点"),
        ("明天凌晨两点", "早上八点", "明天早上八点"),
        ("明天早上五点", "晚上八点", "明天晚上八点"),
    ] {
        test.remind(when, "睡觉");
        let id = test.book.list()[0].id;
        let arguments = json!({"id": id, "when": new});
        let words = test.call("change", arguments, new).unwrap();
        let words = words
            .replace("今晚", "今天晚上")
            .replace("明晚", "明天晚上");
        assert!(words.contains(time), "{when} {new}: {words}");
        test.book.remove(id).unwrap();
    }
}

#[test]
fn sets_and_changes_weekdays_and_calendar_dates() {
    let test = Test::new("dates");
    // December 27, 2026 is a Sunday, so "next Monday" means tomorrow, December 28.
    let words = test.remind("下周一早上九点", "交周报");
    assert_eq!(words, "好，明天上午九点提醒你：交周报。");

    let words = test.remind("3月5号下午三点", "看牙");
    assert_eq!(words, "好，明年三月五号周五下午三点提醒你：看牙。");
    assert!(
        test.book.list().iter().any(|row| row.text == "看牙"
            && row.time.contains("2027")
            && row.time.contains("3月5日"))
    );

    // Editing a >7-day reminder's time only preserves its date; editing its date moves it.
    let change_time = json!({"id": 2, "when": "下午四点"});
    let words = test
        .call("change", change_time, "把2号提醒改成下午四点")
        .unwrap();
    assert_eq!(words, "好，改了，明年三月五号周五下午四点提醒你：看牙。");

    let change_date = json!({"id": 2, "when": "下周日早上八点"});
    let words = test
        .call("change", change_date, "改成下周日早上八点")
        .unwrap();
    assert_eq!(words, "好，改了，明年一月三号周日早上八点提醒你：看牙。");

    // Non-existent date is refused with a clear question.
    let bad = json!({"when": "2月30号早上八点", "text": "测试"});
    let err = test
        .call("set", bad, "2月30号早上八点提醒我测试")
        .unwrap_err();
    assert!(err.contains("没有二月三十号"));
}

#[test]
fn weekday_and_weekly_reminders_ring_on_matching_days_only() {
    let mut test = Test::new("weekly");
    // Start: Sunday 2026-12-27 09:00.
    let words = test.remind("每个工作日早上九点", "");
    assert_eq!(words, "好，每个工作日上午九点叫你。");
    let words = test.remind("每周二和周四上午十点", "健身");
    assert_eq!(words, "好，每周二和周四上午十点提醒你：健身。");
    let words = test.remind("每周一下午三点", "开会");
    assert_eq!(words, "好，每周一下午三点提醒你：开会。");

    let list = test.call("list", json!({}), "").unwrap();
    assert!(list.contains("每个工作日上午九点，叫你一声"), "{list}");
    assert!(list.contains("每周一下午三点，开会"), "{list}");
    assert!(list.contains("每周二和周四上午十点，健身"), "{list}");

    // Window list shows clear recurrence text.
    let rows = test.book.list();
    assert!(
        rows.iter().any(|r| r.time == "每个工作日 09:00"),
        "{rows:?}"
    );
    assert!(rows.iter().any(|r| r.time == "每周一 15:00"), "{rows:?}");
    assert!(
        rows.iter().any(|r| r.time == "每周二、周四 10:00"),
        "{rows:?}"
    );

    // Monday 09:00 -> workday rings.
    test.pass(24 * HOUR);
    assert_eq!(test.ring().unwrap(), "到点了，你让我这时候叫你。");
    test.book.settle().unwrap();
    // Monday 15:00 -> Monday meeting rings.
    test.pass(6 * HOUR);
    assert_eq!(test.ring().unwrap(), "到点了，提醒你：开会。");
    test.book.settle().unwrap();
    // Tuesday 09:00 -> workday rings.
    test.pass(18 * HOUR);
    assert_eq!(test.ring().unwrap(), "到点了，你让我这时候叫你。");
    test.book.settle().unwrap();
    // Tuesday 10:00 -> Tue/Thu rings.
    test.pass(HOUR);
    assert_eq!(test.ring().unwrap(), "到点了，提醒你：健身。");
    test.book.settle().unwrap();
    // Wednesday 09:00 -> workday rings; Wednesday 10:00 -> Tue/Thu does NOT ring.
    test.pass(23 * HOUR);
    assert_eq!(test.ring().unwrap(), "到点了，你让我这时候叫你。");
    test.book.settle().unwrap();
    test.pass(HOUR);
    assert_eq!(test.ring(), None);
    // Thursday 09:00 & 10:00 -> both ring.
    test.pass(23 * HOUR);
    assert_eq!(test.ring().unwrap(), "到点了，你让我这时候叫你。");
    test.book.settle().unwrap();
    test.pass(HOUR);
    assert_eq!(test.ring().unwrap(), "到点了，提醒你：健身。");
    test.book.settle().unwrap();
    // Friday 09:00 -> workday rings.
    test.pass(23 * HOUR);
    assert_eq!(test.ring().unwrap(), "到点了，你让我这时候叫你。");
    test.book.settle().unwrap();
    // Saturday 09:00 & Sunday 09:00 -> neither rings!
    test.restart(24 * HOUR);
    assert_eq!(test.ring(), None);
    test.pass(24 * HOUR);
    assert_eq!(test.ring(), None);
    // Next Monday 09:00 -> workday rings again.
    test.pass(24 * HOUR);
    assert_eq!(test.ring().unwrap(), "到点了，你让我这时候叫你。");
}

#[test]
fn changes_cancels_and_snoozes_weekly_reminders() {
    let test = Test::new("weekly-change");
    // Start: Sunday 2026-12-27 09:00.
    test.remind("每个工作日早上九点", "站会");

    // Changing only the time preserves weekday recurrence.
    let words = test
        .call(
            "change",
            json!({"id": 1, "when": "上午十点"}),
            "改成上午十点",
        )
        .unwrap();
    assert_eq!(words, "好，改了，每个工作日上午十点提醒你：站会。");

    // Changing to a one-shot or shifting while not ringing is refused.
    assert!(
        test.call(
            "change",
            json!({"id": 1, "when": "明天上午十点"}),
            "改成明天上午十点"
        )
        .is_err()
    );
    assert!(
        test.call(
            "change",
            json!({"id": 1, "when": "推迟半小时"}),
            "推迟半小时"
        )
        .is_err()
    );

    // Changing recurrence to specific weekdays works.
    let words = test
        .call(
            "change",
            json!({"id": 1, "when": "每周一三五下午两点"}),
            "改成每周一三五下午两点",
        )
        .unwrap();
    assert_eq!(words, "好，改了，每周一、周三和周五下午两点提醒你：站会。");

    // Ring on Monday 14:00, snooze 20 min, settle, still rings Wednesday 14:00.
    test.pass(29 * HOUR);
    assert_eq!(test.ring().unwrap(), "到点了，提醒你：站会。");
    test.call(
        "change",
        json!({"id": 1, "when": "二十分钟后"}),
        "二十分钟后再说",
    )
    .unwrap();
    test.pass(20 * MINUTE);
    assert_eq!(test.ring().unwrap(), "到点了，提醒你：站会。");
    test.book.settle().unwrap();
    test.pass(48 * HOUR - 20 * MINUTE);
    assert_eq!(test.ring().unwrap(), "到点了，提醒你：站会。");
    test.book.settle().unwrap();

    // Cancel confirms with recurrence.
    let words = test.call("cancel", json!({"id": 1}), "").unwrap();
    assert_eq!(words, "好，取消了：每周一、周三和周五下午两点，站会。");
    assert!(test.book.list().is_empty());
}

#[test]
fn weekly_handles_missed_sleep_timezone_and_dst() {
    let mut test = Test::new("weekly-edge");
    // Start: Sunday 2026-12-27 09:00.
    test.remind("每周一中午十二点", "周报");
    // Sleep 10 days (misses Monday Dec 28 and Monday Jan 4): makes up once.
    test.restart(10 * 24 * HOUR);
    let words = test.ring().unwrap();
    assert!(words.contains("刚才错过了一个提醒"), "{words}");
    assert!(words.contains("周报"), "{words}");
    test.pass(MINUTE);
    assert_eq!(test.ring(), None);
    test.book.settle().unwrap();
    // Next Monday (2027-01-11 12:00) is 5 days + 2 hours + 59 minutes away.
    test.pass(5 * 24 * HOUR + 2 * HOUR + 59 * MINUTE);
    assert_eq!(test.ring().unwrap(), "到点了，提醒你：周报。");
    test.book.settle().unwrap();

    // Clock set back by 30 days (from Mon Jan 11 -> Sat Dec 12) does not silence it for a month:
    // next Monday Dec 14 12:00 is 2 days away.
    test.set_clock(-30 * 24 * HOUR);
    assert_eq!(test.ring(), None);
    test.pass(2 * 24 * HOUR);
    assert_eq!(test.ring().unwrap(), "到点了，提醒你：周报。");
    test.book.settle().unwrap();

    // Autumn DST fold: repeated hour rings only once.
    let dst = Test::new("weekly-dst");
    // Start Sunday 09:00; advance to Monday 09:00.
    dst.pass(24 * HOUR);
    dst.remind("每周一中午十二点", "吃饭");
    let nine = dst.clock.now();
    dst.clock.0.lock().unwrap().autumn = nine + 3 * HOUR + 30 * MINUTE;
    dst.pass(3 * HOUR + 40 * MINUTE);
    assert!(dst.ring().is_some());
    dst.pass(SECOND);
    assert_eq!(dst.ring(), None);
    dst.book.settle().unwrap();
    dst.pass(20 * MINUTE);
    assert_eq!(dst.ring(), None);
    dst.pass(7 * 24 * HOUR - SECOND);
    assert!(dst.ring().is_some());
}

#[test]
fn says_all_of_them_where_no_page_shows_them() {
    let test = Test::new("all");
    for text in ["一", "二", "三", "四", "五", "六"] {
        test.remind("十分钟后", &format!("第{text}件"));
    }
    let list = || test.call("list", json!({}), "有哪些提醒").unwrap();
    assert!(list().contains("提醒页") && !list().contains("第六件"));
    test.book.say_all();
    assert!(!list().contains("提醒页") && list().contains("第六件"));
    test.pass(10 * MINUTE);
    let ring = test.ring().unwrap();
    assert!(
        !ring.contains("提醒页") && ring.contains("第六件"),
        "{ring}"
    );
}
