//! The library against a real Host.

mod support;

use nexus_link::{LinkError, LinkState, Session, WatchEvent};
use serde_json::{Value, json};
use std::{thread, time::Duration};
use support::{Host, SOON, down, join, quiet, registered, wake};

fn send(from: &Session, to: &Session, text: &str) -> String {
    let args = json!({"to": to.address(), "text": text, "expectsReply": false});
    let sent = from.call("send", args).unwrap();
    sent["messageId"].as_str().unwrap().into()
}

fn stop(session: &Session) {
    session.event("Stop", Value::Null).unwrap();
}

#[test]
fn sessions_see_each_other_and_exchange_messages() {
    let host = Host::start();
    let (worker, _states) = host.link(&host.relay, "worker");
    let (other, _others) = host.link(&host.relay, "other");
    let (one, one_events) = join(&worker, "mr-six", "one");
    let (two, two_events) = join(&worker, "mr-six", "two");
    let (asker, asker_events) = join(&other, "mr-six", "asker");

    let peers = asker.call("peers", json!({})).unwrap();
    let titles: Vec<_> = peers["peers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| &p["title"])
        .collect();
    assert!(titles.contains(&&json!("title of one")) && titles.contains(&&json!("title of two")));

    let args = json!({"to": one.address(), "text": "what is the weather?"});
    let sent = asker.call("send", args).unwrap();
    let got = wake(&one_events);
    assert!(got.text.contains("what is the weather?"));
    one.handled(&got).unwrap();
    one.event("UserPromptSubmit", json!({"title": "weather"}))
        .unwrap();
    let answer = json!({"messageId": sent["messageId"], "text": "sunny", "expectsReply": false});
    one.call("reply", answer).unwrap();
    stop(&one);
    assert!(wake(&asker_events).text.contains("sunny"));

    // Its turn is over: the next message comes, and the session beside it gets none of this.
    send(&asker, &one, "thanks");
    let got = wake(&one_events);
    assert!(got.text.contains("thanks") && !got.text.contains("what is the weather?"));
    quiet(&two_events);

    two.end().unwrap();
    let peers = asker.call("peers", json!({})).unwrap();
    let ids: Vec<_> = peers["peers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| &p["id"])
        .collect();
    assert_eq!(ids, [&json!("mr-six:one")]);
}

#[test]
fn a_message_that_was_not_confirmed_is_handled_once() {
    let host = Host::start();
    let (worker, states) = host.link(&host.relay, "worker");
    let direct = host.relay.another();
    let (other, _others) = host.link(&direct, "other");
    let (task, events) = join(&worker, "mr-six", "task");
    let (asker, _asked) = join(&other, "mr-six", "asker");

    let first = send(&asker, &task, "first");
    let got = wake(&events);
    assert_eq!(got.message_ids, [first]);
    host.relay.cut();
    down(&states);
    host.relay.restore();
    assert_eq!(states.recv_timeout(SOON), Ok(LinkState::Connected));
    registered(&events);
    // The Host has taken the delivery back and brings the message again after this turn.
    task.handled(&got).unwrap();
    stop(&task);
    quiet(&events);

    let second = send(&asker, &task, "second");
    let got = wake(&events);
    assert_eq!(got.message_ids, [second]);
    assert!(got.repeated.is_empty());
}

#[test]
fn a_handled_message_does_not_come_again_after_a_restart_of_the_program() {
    let host = Host::start();
    let direct = host.relay.another();
    let (other, _others) = host.link(&direct, "other");
    let (asker, _asked) = join(&other, "mr-six", "asker");
    let (worker, states) = host.link(&host.relay, "worker");
    let (task, events) = join(&worker, "mr-six", "task");

    let first = send(&asker, &task, "first");
    let got = wake(&events);
    host.relay.cut();
    down(&states);
    task.handled(&got).unwrap(); // The Host does not hear of it.
    drop(worker);
    drop(task);
    host.relay.restore();

    let (worker, _states) = host.link(&host.relay, "worker");
    let (task, events) = join(&worker, "mr-six", "task");
    quiet(&events);
    let second = send(&asker, &task, "second");
    assert_eq!(wake(&events).message_ids, [second]);
    drop(worker);
    drop(task);

    // Nobody handled the second one: it comes again, and the first one still does not.
    let (worker, _states) = host.link(&host.relay, "worker");
    let (_task, events) = join(&worker, "mr-six", "task");
    let got = wake(&events);
    assert!(got.text.contains("second") && !got.message_ids.contains(&first));
}

#[test]
fn meeting_news_that_comes_with_a_handled_message_is_not_lost() {
    let host = Host::start();
    let (worker, states) = host.link(&host.relay, "worker");
    let direct = host.relay.another();
    let (other, _others) = host.link(&direct, "other");
    let (task, events) = join(&worker, "mr-six", "task");
    let (asker, _asked) = join(&other, "mr-six", "asker");
    let started = asker.call("start_meeting", json!({"topic": "plan"}));
    let meeting = started.unwrap()["meetingId"].clone();
    task.call("join_meeting", json!({"meetingId": meeting}))
        .unwrap();

    let first = send(&asker, &task, "first");
    let got = wake(&events);
    host.relay.cut();
    down(&states);
    task.handled(&got).unwrap(); // The Host does not hear of it.
    let news = json!({"meetingId": meeting, "message": "the news"});
    asker.call("send_message", news).unwrap();
    host.relay.restore();
    registered(&events);
    stop(&task);
    let got = wake(&events);
    assert!(got.text.contains("the news"), "{}", got.text);
    assert_eq!(got.repeated, [first]);
}

#[test]
fn sessions_come_back_after_a_restart_of_the_host() {
    let mut host = Host::start();
    let (worker, states) = host.link(&host.relay, "worker");
    let (one, one_events) = join(&worker, "mr-six", "one");
    let (_two, two_events) = join(&worker, "mr-six", "two");

    host.relay.cut();
    down(&states);
    assert!(!worker.connected());
    assert_eq!(one.call("peers", json!({})), Err(LinkError::NotConnected));
    host.restart();
    let direct = host.relay.another();
    let (other, _others) = host.link(&direct, "other");
    let (asker, _asked) = join(&other, "mr-six", "asker");
    send(&asker, &one, "while you were away");
    host.relay.restore();

    assert_eq!(states.recv_timeout(SOON), Ok(LinkState::Connected));
    registered(&one_events);
    registered(&two_events);
    assert!(wake(&one_events).text.contains("while you were away"));
    let peers = asker.call("peers", json!({})).unwrap();
    assert_eq!(peers["peers"].as_array().unwrap().len(), 2);
}

#[test]
fn a_call_without_an_answer_fails_with_the_connection_and_is_not_sent_again() {
    let host = Host::start();
    let (worker, states) = host.link(&host.relay, "worker");
    let direct = host.relay.another();
    let (other, _others) = host.link(&direct, "other");
    let (task, events) = join(&worker, "mr-six", "task");
    let (asker, asked) = join(&other, "mr-six", "asker");

    host.relay.mute();
    thread::scope(|scope| {
        let args = json!({"to": asker.address(), "text": "once"});
        let call = scope.spawn(|| task.call("send", args));
        thread::sleep(Duration::from_millis(100));
        assert!(!call.is_finished());
        host.relay.cut();
        assert_eq!(call.join().unwrap(), Err(LinkError::Lost));
    });
    down(&states);
    host.relay.restore();
    registered(&events);
    quiet(&asked);
}

#[test]
fn a_watch_is_up_to_date_after_a_break() {
    let host = Host::start();
    let (worker, states) = host.link(&host.relay, "worker");
    let direct = host.relay.another();
    let (other, _others) = host.link(&direct, "other");
    let next = |watch: &std::sync::mpsc::Receiver<WatchEvent>| watch.recv_timeout(SOON).unwrap();
    let put = |key: &str, value: Value| WatchEvent::Put {
        key: key.into(),
        value,
    };

    other.put("todo", "list/changed", json!(1)).unwrap();
    other
        .put("todo", "list/deleted", json!({"a": [null]}))
        .unwrap();
    assert_eq!(
        other.get("todo", "list/deleted"),
        Ok(Some(json!({"a": [null]})))
    );
    assert_eq!(other.get("todo", "none"), Ok(None));

    // The two overlap, and the Host tells the link each change once.
    let list = worker.watch("todo", "list/");
    let all = worker.watch("todo", "");
    let before = vec![
        ("list/changed".to_owned(), json!(1)),
        ("list/deleted".to_owned(), json!({"a": [null]})),
    ];
    assert_eq!(next(&list), WatchEvent::All(before.clone()));
    assert_eq!(next(&all), WatchEvent::All(before));
    other.put("todo", "list/changed", json!(2)).unwrap();
    other.put("todo", "other", Value::Null).unwrap();
    assert_eq!(next(&list), put("list/changed", json!(2)));
    assert_eq!(next(&all), put("list/changed", json!(2)));
    assert_eq!(next(&all), put("other", Value::Null));

    host.relay.cut();
    down(&states);
    other.put("todo", "list/changed", json!(3)).unwrap();
    other.delete("todo", "list/deleted").unwrap();
    host.relay.restore();
    let after = vec![("list/changed".to_owned(), json!(3))];
    assert_eq!(next(&list), WatchEvent::All(after.clone()));
    assert_eq!(other.list("todo", "list/"), Ok(after));
    assert!(matches!(next(&all), WatchEvent::All(items) if items.len() == 2));

    other.delete("todo", "list/changed").unwrap();
    let deleted = WatchEvent::Deleted {
        key: "list/changed".into(),
    };
    assert_eq!(next(&list), deleted);
    assert_eq!(next(&all), deleted);
    quiet(&list);
    quiet(&all);
}
