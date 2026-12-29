//! Asks one cloud model after the other until one answers. The last one is there for when the others
//! cannot, so it is never left out.

use crate::{
    cloud::{Cloud, Failure},
    gate::Place,
};
use nexus_core::{Brain, Busy, Cancel, Delta, Error, Message, Role, SPEECH, Tool};
use nexus_settings::Provider;
use std::{
    sync::Mutex,
    time::{Duration, Instant, SystemTime},
};

/// How long one is left out after its first failure. This doubles with every further one in a row,
/// unless the service itself says when to come back.
const REST: Duration = Duration::from_secs(30);
const LONGEST_REST: Duration = Duration::from_secs(10 * 60);
/// The most that a service can ask for.
const LONGEST_WAIT: Duration = Duration::from_secs(24 * 60 * 60);

pub struct Relay {
    members: Vec<Member>,
    /// Gets the place of the one that has begun to answer.
    pub report: Box<dyn Fn(usize) + Send + Sync>,
    /// For the log: the providers that are not members, with the reasons.
    pub not_asked: String,
    rest: Duration,
}

struct Member {
    name: String,
    model: String,
    cloud: Cloud,
    rest: Mutex<Rest>,
}

#[derive(Clone, Copy, Default, PartialEq)]
struct Rest {
    /// In a row.
    failures: u32,
    /// By the clock, which goes on while the computer sleeps.
    until: Option<SystemTime>,
    /// The service itself has said when to come back.
    told: bool,
}

impl Relay {
    pub fn new(providers: Vec<Provider>) -> Result<Self, Error> {
        if providers.is_empty() {
            return Err("no model to ask".into());
        }
        let member = |provider: Provider| {
            Ok(Member {
                name: provider.name.clone(),
                model: provider.model.clone(),
                cloud: Cloud::new(provider)?,
                rest: Mutex::default(),
            })
        };
        Ok(Self {
            members: providers
                .into_iter()
                .map(member)
                .collect::<Result<_, Error>>()?,
            report: Box::new(|_| {}),
            not_asked: String::new(),
            rest: REST,
        })
    }

    #[cfg(test)]
    pub fn for_test(clouds: Vec<Cloud>) -> Self {
        let member = |cloud| Member {
            name: String::new(),
            model: String::new(),
            cloud,
            rest: Mutex::default(),
        };
        Self {
            members: clouds.into_iter().map(member).collect(),
            report: Box::new(|_| {}),
            not_asked: String::new(),
            rest: REST,
        }
    }

    /// Leave this one out for a while. `asked` is its rest at the time of the request. Returns the new
    /// one, unless a request at the same time has met the same failure already.
    fn put_off(&self, member: &Member, failure: &Failure, asked: Rest) -> Option<Rest> {
        let mut rest = member.rest.lock().unwrap();
        let now = SystemTime::now();
        if *rest != asked
            && let Some(until) = rest.until.filter(|until| *until > now)
        {
            if let Some(wait) = failure.wait {
                rest.until = Some(until.max(now + wait.min(LONGEST_WAIT)));
                rest.told = true;
            }
            return None;
        }
        let doubled = self.rest * 2_u32.pow(rest.failures.min(10));
        let time = match failure.wait {
            Some(wait) => wait.min(LONGEST_WAIT),
            None => doubled.min(LONGEST_REST),
        };
        rest.failures += 1;
        rest.until = Some(now + time);
        rest.told = failure.wait.is_some();
        log::warn!("leave out {} for {} s", member.name, time.as_secs());
        Some(*rest)
    }

    /// Everything that a failure depends on in one line: who failed and why, who takes over, and why
    /// the others do not.
    fn situation(&self, failed: usize, failure: &Failure) -> String {
        let last = self.members.len() - 1;
        let mut next = (failed + 1..=last).filter(|at| *at == last || !self.members[*at].rests());
        let next = next.next().filter(|_| !failure.begun);
        let members = self.members.iter().enumerate().map(|(at, member)| {
            let state = if at == failed {
                format!("failed, {}", failure.reason)
            } else if Some(at) == next {
                "takes over".into()
            } else if let Some(left) = member.left() {
                format!("left out for {} s more", left.as_secs())
            } else {
                "ready".into()
            };
            format!("{}. {} ({}) {state}", at + 1, member.name, member.model)
        });
        let members = members.collect::<Vec<_>>().join("; ");
        let nobody = if next.is_none() {
            "; nobody takes over"
        } else {
            ""
        };
        format!("{members}{nobody}; not asked: {}", self.not_asked)
    }
}

impl Member {
    /// The model does not know by itself which one it is, and the user may ask.
    fn introduce(&self, messages: &[Message]) -> Vec<Message> {
        let mut messages = messages.to_vec();
        if let Some(first) = messages.first_mut().filter(|it| it.role == Role::System)
            && !self.model.is_empty()
        {
            let (name, model) = (&self.name, &self.model);
            first.content += &format!("\n你现在用的模型是 {name} 的 {model}。");
        }
        messages
    }

    fn rests(&self) -> bool {
        self.left().is_some()
    }

    /// How long it is still left out.
    fn left(&self) -> Option<Duration> {
        let until = self.rest.lock().unwrap().until?;
        until.duration_since(SystemTime::now()).ok()
    }
}

impl Brain for Relay {
    fn answer(
        &self,
        messages: &[Message],
        tools: &[Tool],
        cancel: &Cancel,
        emit: &mut dyn FnMut(Delta),
    ) -> Result<(), Error> {
        self.ask(messages, tools, cancel, Place::First, emit)
    }

    fn answer_behind(
        &self,
        messages: &[Message],
        tools: &[Tool],
        cancel: &Cancel,
        emit: &mut dyn FnMut(Delta),
    ) -> Result<(), Error> {
        self.ask(messages, tools, cancel, Place::Behind, emit)
    }
}

impl Relay {
    fn ask(
        &self,
        messages: &[Message],
        tools: &[Tool],
        cancel: &Cancel,
        queue: Place,
        emit: &mut dyn FnMut(Delta),
    ) -> Result<(), Error> {
        let (last, others) = self.members.split_last().ok_or("no model to ask")?;
        let ask = |place, member: &Member, emit: &mut dyn FnMut(Delta)| {
            let begin = Instant::now();
            let mut told = false;
            let messages = member.introduce(messages);
            let result = member
                .cloud
                .ask_at(queue, &messages, tools, cancel, &mut |delta| {
                    if !told {
                        told = true;
                        let time = begin.elapsed().as_millis();
                        log::info!("{} answers after {time} ms", member.name);
                        (self.report)(place);
                    }
                    emit(delta);
                });
            if let Err(Failure {
                error,
                reason,
                begun,
                ..
            }) = &result
            {
                let part = if *begun { " within its answer" } else { "" };
                let time = begin.elapsed().as_millis();
                log::warn!("{} failed{part} after {time} ms: {reason}", member.name);
                log::warn!(target: SPEECH, "{} failed: {error}", member.name);
            }
            result
        };
        let mut before = Vec::new();
        for (place, member) in others.iter().enumerate() {
            if member.rests() {
                log::debug!("{} is left out", member.name);
                continue;
            }
            let asked = *member.rest.lock().unwrap();
            let result = ask(place, member, emit);
            if cancel.cancelled() {
                return Ok(());
            }
            let failure = match result {
                Ok(true) => {
                    let mut rest = member.rest.lock().unwrap();
                    // Another request may have been refused meanwhile.
                    if *rest == asked {
                        *rest = Rest::default();
                    }
                    return Ok(());
                }
                Ok(false) => {
                    log::warn!("{} said nothing", member.name);
                    Failure::empty()
                }
                Err(failure) => failure,
            };
            let rest = self.put_off(member, &failure, asked);
            // One that said when to come back does not answer earlier.
            if let Some(rest) = rest.filter(|rest| !rest.told) {
                before.push((member, asked, rest));
            }
            log::warn!("models: {}", self.situation(place, &failure));
            // What has been said cannot be taken back, so another one must not begin again.
            if failure.begun {
                return Err(failure.error);
            }
            failure.tell();
        }
        let result = ask(others.len(), last, emit);
        if cancel.cancelled() {
            return Ok(());
        }
        let result = match result {
            Ok(false) => {
                log::warn!("{} said nothing", last.name);
                Err(Failure::empty())
            }
            result => result,
        };
        if let Err(failure) = &result {
            log::warn!("models: {}", self.situation(others.len(), failure));
        }
        if let Err(failure) = &result
            && !failure.begun
        {
            // Nobody answered, perhaps because of the connection here, so ask them all next time.
            for (member, asked, ours) in before {
                let mut rest = member.rest.lock().unwrap();
                // Another request may have learned more meanwhile.
                if *rest == ours {
                    *rest = asked;
                }
            }
        }
        result.map(drop).map_err(|failure| {
            if !failure.busy {
                return failure.error;
            }
            let mut wait = failure.wait;
            // Somebody else may be back sooner than one whose share of the day is spent.
            if let Some(long) = wait.filter(|wait| *wait > LONGEST_REST) {
                let left = others
                    .iter()
                    .map(|member| member.left().unwrap_or_default());
                let least = left.fold(long, Duration::min);
                if least.is_zero() {
                    return failure.error;
                }
                wait = Some(least);
            }
            Busy {
                text: failure.error.to_string(),
                wait,
            }
            .into()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::{Read, Write},
        net::TcpListener,
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
        thread,
    };

    fn tools() -> [Tool; 1] {
        [Tool {
            name: "run_task".into(),
            description: String::new(),
            parameters: serde_json::json!({"type": "object"}),
        }]
    }

    const OK: &str = "HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n";
    const BUSY: &str = "HTTP/1.1 429 Too Many Requests\r\nConnection: close\r\n\r\n";

    /// A service that sends these parts with a pause after each, and then ends the answer or stays
    /// silent until the other side has gone.
    struct Service {
        url: String,
        asked: Arc<AtomicUsize>,
        left: Arc<AtomicUsize>,
    }

    fn serve(parts: Vec<String>, pause: Duration, ends: bool) -> Service {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let service = Service {
            url: format!("http://{}", listener.local_addr().unwrap()),
            asked: Arc::default(),
            left: Arc::default(),
        };
        let (asked, left) = (service.asked.clone(), service.left.clone());
        thread::spawn(move || {
            for stream in listener.incoming() {
                let (mut stream, parts) = (stream.unwrap(), parts.clone());
                asked.fetch_add(1, Ordering::SeqCst);
                let left = left.clone();
                thread::spawn(move || {
                    let mut request = Vec::new();
                    let mut buffer = [0; 4096];
                    while !request.ends_with(b"}") {
                        let count = stream.read(&mut buffer).unwrap();
                        request.extend(&buffer[..count]);
                    }
                    for part in parts {
                        if stream.write_all(part.as_bytes()).is_err() {
                            break;
                        }
                        thread::sleep(pause);
                    }
                    if !ends {
                        let _ = stream.read_to_end(&mut Vec::new());
                        left.fetch_add(1, Ordering::SeqCst);
                    }
                });
            }
        });
        service
    }

    fn word(text: &str) -> String {
        format!("data: {{\"choices\":[{{\"delta\":{{\"content\":\"{text}\"}}}}]}}\n\n")
    }

    fn says(text: &str) -> Service {
        serve(
            vec![format!("{OK}{}data: [DONE]\n\n", word(text))],
            Duration::ZERO,
            true,
        )
    }

    fn replies(reply: &str) -> Service {
        serve(vec![reply.into()], Duration::ZERO, true)
    }

    fn silent(parts: &[&str]) -> Service {
        serve(
            parts.iter().map(|part| part.to_string()).collect(),
            Duration::ZERO,
            false,
        )
    }

    fn relay(services: &[&Service]) -> Relay {
        let provider = |service: &&Service| Provider {
            name: "a service".into(),
            base_url: service.url.clone(),
            ..Provider::default()
        };
        Relay::new(services.iter().map(provider).collect()).unwrap()
    }

    fn ask(relay: &Relay) -> (Result<(), Error>, Vec<Delta>) {
        let mut said = Vec::new();
        let result = relay.answer(&[], &tools(), &Cancel::default(), &mut |delta| {
            said.push(delta)
        });
        (result, said)
    }

    fn text(text: &str) -> Vec<Delta> {
        vec![Delta::Text(text.into())]
    }

    fn left(member: &Member) -> Duration {
        let until = member.rest.lock().unwrap().until.unwrap();
        until.duration_since(SystemTime::now()).unwrap()
    }

    fn asked(service: &Service) -> usize {
        service.asked.load(Ordering::SeqCst)
    }

    #[test]
    fn the_first_that_can_answers_and_the_others_are_not_asked() {
        let (first, last) = (says("一"), says("二"));
        let relay = relay(&[&first, &last]);
        for _ in 0..2 {
            assert_eq!(ask(&relay).1, text("一"));
        }
        assert_eq!((asked(&first), asked(&last)), (2, 0));
    }

    #[test]
    fn one_that_fails_is_replaced_and_left_out_for_a_while() {
        let empty = format!("{OK}data: [DONE]\n\n");
        for reply in [BUSY, OK, &empty, "nonsense"] {
            let (first, last) = (replies(reply), says("二"));
            let mut relay = relay(&[&first, &last]);
            relay.rest = Duration::from_millis(500);
            for _ in 0..2 {
                let (result, said) = ask(&relay);
                result.unwrap();
                assert_eq!(said, text("二"), "{reply}");
            }
            assert_eq!(asked(&first), 1, "{reply}");
            thread::sleep(Duration::from_millis(550));
            assert!(ask(&relay).0.is_ok());
            assert_eq!((asked(&first), asked(&last)), (2, 3), "{reply}");
        }
    }

    #[test]
    fn tells_who_answers() {
        let line_break = format!("{OK}{}data: [DONE]\n\n", word("\\n"));
        let (first, second) = (replies(&line_break), replies(BUSY));
        let third = says("三");
        let mut relay = relay(&[&first, &second, &third]);
        let reports = Arc::new(Mutex::new(Vec::new()));
        let to = reports.clone();
        relay.report = Box::new(move |place| to.lock().unwrap().push(place));
        ask(&relay).0.unwrap();
        assert_eq!(*reports.lock().unwrap(), [2]);
        relay.members.truncate(2);
        assert!(ask(&relay).0.is_err());
        assert_eq!(*reports.lock().unwrap(), [2]);
    }

    #[test]
    fn every_failure_in_a_row_doubles_the_rest_and_the_service_can_say_when() {
        let service = replies(BUSY);
        let relay = relay(&[&service, &service]);
        let member = &relay.members[0];
        let failure = |seconds: Option<u64>| Failure {
            wait: seconds.map(Duration::from_secs),
            ..Failure::empty()
        };
        let left = |wait| {
            let asked = *member.rest.lock().unwrap();
            relay.put_off(member, &failure(wait), asked);
            left(member).as_secs_f64().round() as u64
        };
        assert_eq!((left(None), left(None), left(None)), (30, 60, 120));
        assert_eq!((left(Some(2)), left(Some(1_000_000))), (2, 86_400));
        for _ in 0..40 {
            left(None);
        }
        assert_eq!(left(None), 600);
    }

    #[test]
    fn a_short_limit_ends_when_the_service_says_and_a_spent_day_at_midnight() {
        let rest = |reply: &str| {
            let relay = relay(&[&replies(reply), &says("二")]);
            ask(&relay).0.unwrap();
            left(&relay.members[0]).as_secs_f64().round() as u64
        };
        let busy = BUSY.trim_end();
        assert_eq!(rest(&format!("{busy}\r\nRetry-After: 2\r\n\r\n")), 2);
        let refused = |code| format!(r#"{BUSY}{{"errors":[{{"message":"no","code":{code}}}]}}"#);
        assert_eq!(rest(&refused(3040)), 30);
        let now = SystemTime::UNIX_EPOCH.elapsed().unwrap().as_secs();
        let other = r#"{"internalCode":4006,"message":"used up your daily free allocation of"}"#;
        for reply in [refused(3036), format!("{BUSY}{other}")] {
            let midnight = now + rest(&reply);
            assert!((midnight + 5) % 86_400 < 10, "{midnight}");
        }
    }

    #[test]
    fn one_that_is_slow_is_waited_for_and_nobody_else_is_asked() {
        // Without an answer at all, in a queue, thinking first, and within a call.
        let thinks = "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"嗯\"}}]}\n\n";
        let words = format!("{}data: [DONE]\n\n", word("慢"));
        let call = format!("{REST_OF_CALL}\n\ndata: [DONE]\n\n");
        let cases = [
            ["".into(), format!("{OK}{words}")],
            [format!("{OK}: waiting\n\n"), words.clone()],
            [format!("{OK}{thinks}"), words.clone()],
            [format!("{OK}{}", word("\\n")), words],
            [format!("{OK}{CALL}\n\n"), call],
        ];
        let slow = |parts: &[String; 2], behind: bool| {
            let pause = Duration::from_secs(3);
            let (first, last) = (serve(parts.to_vec(), pause, true), says("二"));
            let relay = relay(&[&first, &last]);
            let mut said = Vec::new();
            let emit = &mut |delta| said.push(delta);
            let begin = Instant::now();
            let result = if behind {
                relay.answer_behind(&[], &tools(), &Cancel::default(), emit)
            } else {
                relay.answer(&[], &tools(), &Cancel::default(), emit)
            };
            result.unwrap();
            assert!(begin.elapsed() >= pause);
            let call = matches!(&said[..], [Delta::Call(call)] if call.arguments["task"] == "看");
            assert!(call || said == text("慢"), "{said:?}");
            assert_eq!((asked(&first), asked(&last)), (1, 0));
            assert!(!relay.members[0].rests());
        };
        thread::scope(|scope| {
            for parts in &cases {
                for behind in [false, true] {
                    scope.spawn(move || slow(parts, behind));
                }
            }
        });
    }

    #[test]
    fn nobody_begins_again_once_something_was_said() {
        // The stream breaks within a line.
        let first = replies(&format!("{OK}{}data: {{", word("一")));
        let last = says("二");
        let relay = relay(&[&first, &last]);
        let (result, said) = ask(&relay);
        assert!(result.is_err());
        assert_eq!((said, asked(&last)), (text("一"), 0));
        // It is left out from the next question on.
        assert_eq!(ask(&relay).1, text("二"));
    }

    const CALL: &str = r#"data: {"choices":[{"delta":{"tool_calls":[{"index":0,"id":"a","type":"function","function":{"name":"run_task","arguments":"{\"task\":"}}]}}]}"#;
    const REST_OF_CALL: &str = r#"data: {"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"\"看\"}"}}]},"finish_reason":"tool_calls"}]}"#;

    #[test]
    fn a_task_is_proposed_once() {
        let task =
            |delta: &Delta| matches!(delta, Delta::Call(call) if call.arguments["task"] == "看");
        let whole = format!("{OK}{CALL}\n\n{REST_OF_CALL}\n\ndata: [DONE]\n\n");
        // The first one breaks off before the call is complete.
        let first = replies(&format!("{OK}{CALL}\n\n"));
        let (result, said) = ask(&relay(&[&first, &replies(&whole)]));
        result.unwrap();
        assert!(said.len() == 1 && task(&said[0]), "{said:?}");
    }

    #[test]
    fn nobody_is_left_out_when_all_fail() {
        let (first, last) = (replies(BUSY), replies(BUSY));
        let relay = relay(&[&first, &last]);
        for count in 1..3 {
            assert!(ask(&relay).0.unwrap_err().is::<Busy>());
            assert_eq!((asked(&first), asked(&last)), (count, count));
        }
    }

    #[test]
    fn a_long_wait_is_told_unless_somebody_else_can_be_asked_sooner() {
        const SPENT: &str =
            "HTTP/1.1 429 Too Many Requests\r\nRetry-After: 3600\r\nConnection: close\r\n\r\n";
        const DOWN: &str = "HTTP/1.1 503 Service Unavailable\r\nConnection: close\r\n\r\n";
        let wait = |services: &[&Service]| {
            let error = ask(&relay(services)).0.unwrap_err();
            error.downcast::<Busy>().ok().map(|busy| busy.wait.unwrap())
        };
        let spent = replies(SPENT);
        assert_eq!(wait(&[&spent]), Some(Duration::from_secs(3600)));
        let soon = replies(
            "HTTP/1.1 429 Too Many Requests\r\nRetry-After: 60\r\nConnection: close\r\n\r\n",
        );
        let left = wait(&[&soon, &spent]).unwrap();
        assert!((55..=60).contains(&left.as_secs()), "{left:?}");
        assert_eq!(wait(&[&replies(DOWN), &spent]), None);
    }

    #[test]
    fn what_is_wrong_with_a_service_is_known_until_it_answers() {
        use crate::trouble::{self, Problem};
        let busy = replies(BUSY);
        let spent = replies("HTTP/1.1 402 Payment Required\r\nConnection: close\r\n\r\n");
        let wrong = replies("HTTP/1.1 401 Unauthorized\r\nConnection: close\r\n\r\n");
        let good = says("hi");
        let provider = |service: &Service| Provider {
            base_url: service.url.clone(),
            ..Provider::default()
        };
        trouble::note(&provider(&good), Some(Problem::Unreachable));
        assert!(ask(&relay(&[&busy, &spent, &wrong, &good])).0.is_ok());
        let known = [&busy, &spent, &wrong, &good].map(|it| trouble::problem(&provider(it)));
        let expected = [Problem::Busy, Problem::UsedUp, Problem::Refused].map(Some);
        assert_eq!(known, [expected[0], expected[1], expected[2], None]);
    }

    #[test]
    fn the_log_tells_who_failed_who_takes_over_and_who_is_not_asked() {
        let service = replies(BUSY);
        let mut relay = relay(&[&service, &service, &service]);
        relay.not_asked = "Claude turned off".into();
        for (at, name) in ["A", "B", "C"].into_iter().enumerate() {
            relay.members[at].name = name.into();
            relay.members[at].model = "m".into();
        }
        let failure = Failure {
            reason: "429 Too Many Requests".into(),
            ..Failure::empty()
        };
        assert_eq!(
            relay.situation(0, &failure),
            "1. A (m) failed, 429 Too Many Requests; 2. B (m) takes over; 3. C (m) ready; \
             not asked: Claude turned off"
        );
        // Half a second more, because no time at all may pass until the log line.
        let wait = Some(Duration::from_millis(3_600_500));
        relay.put_off(
            &relay.members[1],
            &Failure {
                wait,
                ..Failure::empty()
            },
            Rest::default(),
        );
        let told = relay.situation(0, &failure);
        assert!(
            told.contains("B (m) left out for 3600 s more; 3. C (m) takes over"),
            "{told}"
        );
        let told = relay.situation(2, &failure);
        assert!(
            told.contains("C (m) failed, 429 Too Many Requests; nobody takes over"),
            "{told}"
        );
    }

    #[test]
    fn a_last_one_without_words_fails_like_the_others() {
        let empty = format!("{OK}data: [DONE]\n\n");
        let (first, last) = (replies(BUSY), replies(&empty));
        let relay = relay(&[&first, &last]);
        for count in 1..3 {
            assert!(ask(&relay).0.is_err());
            assert_eq!((asked(&first), asked(&last)), (count, count));
        }
    }

    #[test]
    fn one_that_said_when_to_come_back_is_left_out_even_when_all_fail() {
        let spent = format!(r#"{BUSY}{{"errors":[{{"message":"no","code":3036}}]}}"#);
        let (first, last) = (replies(&spent), replies(BUSY));
        let relay = relay(&[&first, &last]);
        for _ in 0..3 {
            assert!(ask(&relay).0.is_err());
        }
        assert_eq!((asked(&first), asked(&last)), (1, 3));
    }

    #[test]
    fn the_last_one_gets_all_the_time_it_needs() {
        let parts = vec![OK.into(), word("慢"), "data: [DONE]\n\n".into()];
        let slow = serve(parts, Duration::from_millis(600), true);
        assert_eq!(ask(&relay(&[&slow])).1, text("慢"));
    }

    #[test]
    fn cancelling_ends_the_request_and_asks_nobody_else() {
        let (first, last) = (silent(&[OK]), says("二"));
        let relay = relay(&[&first, &last]);
        let cancel = Cancel::default();
        let signal = cancel.clone();
        thread::spawn(move || {
            thread::sleep(Duration::from_millis(200));
            signal.cancel();
        });
        let begin = Instant::now();
        relay
            .answer(&[], &tools(), &cancel, &mut |_| panic!("unexpected answer"))
            .unwrap();
        assert!(begin.elapsed() < Duration::from_secs(1));
        thread::sleep(Duration::from_millis(100));
        assert_eq!((first.left.load(Ordering::SeqCst), asked(&last)), (1, 0));
        assert!(!relay.members[0].rests());
    }

    #[test]
    fn requests_at_the_same_time_do_not_undo_each_other() {
        let service = replies(BUSY);
        let relay = relay(&[&service, &service]);
        let member = &relay.members[0];
        // Three tasks run into the same failure, which is one failure and not three in a row.
        thread::scope(|scope| {
            for _ in 0..3 {
                scope.spawn(|| relay.put_off(member, &Failure::empty(), Rest::default()));
            }
        });
        assert_eq!(left(member).as_secs_f64().round() as u64, 30);

        // The first is slow to fail, and meanwhile the same service tells another task when to come back.
        let first = serve(vec![OK.into()], Duration::from_millis(100), true);
        let last = serve(vec![OK.into()], Duration::from_millis(500), true);
        let relay = self::relay(&[&first, &last]);
        thread::scope(|scope| {
            let task = scope.spawn(|| ask(&relay).0.is_err());
            until(|| asked(&last) == 1);
            let failure = Failure {
                wait: Some(Duration::from_secs(3600)),
                ..Failure::empty()
            };
            relay.put_off(&relay.members[0], &failure, Rest::default());
            assert!(task.join().unwrap());
        });
        assert!(relay.members[0].rests());
    }

    fn until(holds: impl Fn() -> bool) {
        let begin = Instant::now();
        while !holds() {
            assert!(begin.elapsed() < Duration::from_secs(10));
            thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn line_breaks_of_one_that_fails_are_not_part_of_the_answer() {
        let first = serve(vec![format!("{OK}{}", word("\\n"))], Duration::ZERO, true);
        let (result, said) = ask(&relay(&[&first, &says("二")]));
        result.unwrap();
        assert_eq!(said, text("二"));
    }

    #[test]
    fn a_time_to_come_back_can_be_a_date_and_is_never_now() {
        let rest = |after: &str| {
            let reply = format!("{}\r\nRetry-After: {after}\r\n\r\n", BUSY.trim_end());
            let relay = relay(&[&replies(&reply), &says("二")]);
            ask(&relay).0.unwrap();
            left(&relay.members[0]).as_secs()
        };
        let date = httpdate::fmt_http_date(SystemTime::now() + Duration::from_secs(300));
        assert!((290..=300).contains(&rest(&date)), "{}", rest(&date));
        for now in ["0", "Sun, 06 Nov 1994 08:49:37 GMT"] {
            assert!((25..=30).contains(&rest(now)), "{now}: {}", rest(now));
        }
    }

    #[test]
    fn a_cancelled_last_one_has_not_failed() {
        // It breaks off at the moment of the cancellation.
        let broken = format!("{OK}{}\n", word("一").trim_end());
        let service = serve(vec![broken], Duration::ZERO, true);
        let relay = relay(&[&service]);
        for _ in 0..20 {
            let cancel = Cancel::default();
            let result = relay.answer(&[], &tools(), &cancel, &mut |_| {
                thread::sleep(Duration::from_millis(10));
                cancel.cancel();
            });
            result.unwrap();
        }
    }

    #[test]
    fn a_time_to_come_back_outlasts_the_requests_beside_it() {
        // One answers and one fails, while the service refuses another request.
        let told = |parts: Vec<String>, seconds| {
            let first = serve(parts, Duration::from_millis(150), true);
            let last = serve(vec![OK.into()], Duration::from_millis(500), true);
            let relay = relay(&[&first, &last]);
            thread::scope(|scope| {
                let task = scope.spawn(|| ask(&relay).0.is_ok());
                until(|| asked(&first) == 1);
                if seconds < 30 {
                    until(|| asked(&last) == 1);
                }
                let failure = Failure {
                    wait: Some(Duration::from_secs(seconds)),
                    ..Failure::empty()
                };
                relay.put_off(&relay.members[0], &failure, Rest::default());
                task.join().unwrap();
            });
            relay.members[0].rests()
        };
        let answer = vec![
            format!("{OK}{}", word("一")),
            word("二"),
            "data: [DONE]\n\n".into(),
        ];
        assert!(told(answer, 3600));
        assert!(told(vec![OK.into()], 20));
    }
}
