//! A cloud model that answers. [`crate::relay`] decides which one is asked.

use crate::{
    account::{self, Account, LoginError},
    gate::{Gate, KEYS, Place, Turn},
    responses::{self, Broken},
    trouble::{self, Problem},
};
use nexus_core::{Cancel, Delta, Error, Image, Message, Role, Tool, ToolCall};
use nexus_language::tr;
use nexus_services::{
    Protocol, Service,
    chatgpt::{self, Trouble},
};
use nexus_settings::Provider;
use reqwest::{StatusCode, header::RETRY_AFTER};
use serde_json::{Value, json};
use std::{
    cell::Cell,
    collections::{BTreeMap, BTreeSet},
    fmt,
    hash::{DefaultHasher, Hash, Hasher},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering::Relaxed},
    },
    time::{Duration, SystemTime},
};
use tokio::runtime::{Builder, Runtime};

// A service may refuse a request to answer without thinking first.
// Remember each affected model across changes to the conversation, until exit.
static REJECTED: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());

/// Whether the service returned HTTP 400 when asked to turn off thinking for this model.
pub fn thinking_rejected(model: &str) -> bool {
    REJECTED.lock().unwrap().contains(model)
}

/// What is known of each model and pictures, until the program ends.
static SIGHT: Mutex<BTreeMap<String, Sight>> = Mutex::new(BTreeMap::new());

/// A model has refused a question with pictures and taken it without them. That can be the model, a
/// single picture, or a moment of trouble.
#[derive(Default)]
struct Sight {
    /// It has taken a picture.
    proven: bool,
    /// It gets none any more.
    blind: bool,
    /// The service has failed once, which may have had nothing to do with the pictures.
    failed: bool,
    /// The pictures that it does not get again.
    refused: BTreeSet<u64>,
}

impl Sight {
    fn shows(&self, pictures: &BTreeSet<u64>) -> bool {
        !self.blind && self.refused.is_disjoint(pictures)
    }

    fn seen(&mut self) {
        (self.proven, self.failed) = (true, false);
    }

    fn refused(&mut self, status: StatusCode, pictures: BTreeSet<u64>) {
        if status.is_server_error() && (self.proven || !std::mem::replace(&mut self.failed, true)) {
            return;
        }
        // These are others than before, so it is hardly about the pictures. Too many of them say nothing.
        self.blind =
            !self.proven && !self.refused.is_empty() && status != StatusCode::PAYLOAD_TOO_LARGE;
        self.refused.extend(pictures);
    }
}

/// Something short for each of the pictures.
fn pictures(messages: &[Message]) -> BTreeSet<u64> {
    let images = messages.iter().flat_map(|message| &message.images);
    let short = images.map(|image| {
        let mut hasher = DefaultHasher::new();
        image.data.hash(&mut hasher);
        hasher.finish()
    });
    short.collect()
}

/// The last request that used the plan of the ChatGPT account met its limit.
static USED_UP: AtomicBool = AtomicBool::new(false);

/// What the user has to know about the account although somebody else has answered.
static NEWS: Mutex<News> = Mutex::new(News {
    last: String::new(),
    waits: false,
});

struct News {
    /// The same is told only once, until the account works again.
    last: String,
    waits: bool,
}

/// What is wrong with the ChatGPT account, once for each problem. Only for those that another provider
/// has hidden: the last one in the line tells its own failure.
pub fn account_problem() -> Option<String> {
    let mut news = NEWS.lock().unwrap();
    std::mem::take(&mut news.waits).then(|| news.last.clone())
}

/// The account works, or is another one.
pub(crate) fn account_works() {
    USED_UP.store(false, Relaxed);
    *NEWS.lock().unwrap() = News {
        last: String::new(),
        waits: false,
    };
}

/// Whether the plan of the ChatGPT account had reached its limit when it was last asked.
pub fn plan_used_up() -> bool {
    USED_UP.load(Relaxed)
}

/// How often a request in the background looks whether those that go first have left.
const LETS_GO: Duration = Duration::from_millis(50);

/// What pays for a request.
struct Pay {
    /// The key, or a token of the account.
    key: String,
    /// The same word for all keys, and one for each account, see [`Gate::turn`].
    payer: String,
}

/// Any service with the chat completions API, or the Responses API of OpenAI.
pub struct Cloud {
    provider: Provider,
    /// What is special about its service.
    service: &'static dyn Service,
    chat_url: String,
    /// Its plan pays, and not the key.
    account: Option<Account>,
    /// The token of the last request, which no error may show.
    token: Mutex<String>,
    client: reqwest::Client,
    /// None for a service on this computer.
    gate: Option<Gate>,
    /// None only while it is dropped.
    runtime: Option<Runtime>,
}

impl Drop for Cloud {
    /// The system may still be looking up a name, which nobody can stop, so do not wait for it.
    fn drop(&mut self) {
        if let Some(runtime) = self.runtime.take() {
            runtime.shutdown_background();
        }
    }
}

/// Why there is no answer, or not all of it.
pub struct Failure {
    /// For the user. It may have words of the service.
    pub error: Error,
    /// For the log file, without any words of the service.
    pub reason: String,
    /// The service asks to be left alone for this long.
    pub wait: Option<Duration>,
    /// Part of the answer has already been passed on.
    pub begun: bool,
    /// It gets more requests than it takes.
    pub busy: bool,
    /// The user has to do something about the ChatGPT account.
    pub account: bool,
    /// What the user sees where the models are listed. None if it says nothing about the service.
    pub problem: Option<Problem>,
}

/// The service does not want to answer.
#[derive(Debug)]
struct Refused {
    status: StatusCode,
    detail: String,
    wait: Option<Duration>,
    trouble: Option<Trouble>,
}

impl Refused {
    fn problem(&self) -> Option<Problem> {
        /// Whoever has to wait longer has spent the share of the day or of the month.
        const SOON: Duration = Duration::from_secs(10 * 60);
        match (self.trouble, self.status.as_u16()) {
            (Some(Trouble::UsedUp), _) | (_, 402) => Some(Problem::UsedUp),
            (Some(Trouble::NotEligible | Trouble::LoginRefused), _) | (_, 401 | 403) => {
                Some(Problem::Refused)
            }
            (_, 429) if self.wait.is_some_and(|wait| wait > SOON) => Some(Problem::UsedUp),
            (_, 429) => Some(Problem::Busy),
            (Some(Trouble::Unavailable), _) | (_, 500..) => Some(Problem::Unreachable),
            _ => None,
        }
    }
}

impl fmt::Display for Refused {
    fn fmt(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
        match self.trouble {
            Some(trouble) => formatter.write_str(&words(trouble)),
            None => write!(formatter, "{} {}", self.status, self.detail),
        }
    }
}

/// What the user can do about it.
fn words(trouble: Trouble) -> String {
    let page = chatgpt::USAGE_PAGE;
    match trouble {
        Trouble::UsedUp => tr!(
            "ChatGPT 订阅的用量到上限了，可能是订阅本身的，也可能是你给 Mr Six 设的。到 {page} 可以查看和调整。",
            "Your ChatGPT usage limit is reached: that of your plan, or the one you set for Mr Six. Review it at {page}."
        ),
        Trouble::NotEligible => tr!(
            "这个 ChatGPT 账号或工作区现在不能让 Mr Six 使用订阅。可以换账号，或改用 API 密钥。",
            "Mr Six can’t use the plan of this ChatGPT account or workspace. Use another account or an API key."
        ),
        Trouble::LoginRefused => tr!(
            "ChatGPT 没有接受现在的登录。如果一直这样，请到“设置 → 模型 → 当前对话”里退出后重新登录。",
            "ChatGPT didn’t accept the sign-in. If this continues, sign out and in again under Settings → Models → Current chat."
        ),
        Trouble::Unavailable => tr!(
            "ChatGPT 订阅暂时用不了，过一会儿再试。",
            "ChatGPT plan usage is unavailable for the moment. Try again later."
        ),
    }
}

impl std::error::Error for Refused {}

impl Failure {
    fn new(error: Error) -> Self {
        let mut wait = None;
        let mut busy = false;
        let mut account = false;
        let mut problem = None;
        let reason = if let Some(refused) = error.downcast_ref::<Refused>() {
            wait = refused.wait;
            busy = refused.status == StatusCode::TOO_MANY_REQUESTS;
            account = refused.trouble.is_some_and(|it| it != Trouble::Unavailable);
            problem = refused.problem();
            match refused.trouble {
                Some(trouble) => format!("{}, {trouble:?}", refused.status),
                None => refused.status.to_string(),
            }
        } else if let Some(error) = error.downcast_ref::<LoginError>() {
            account = *error != LoginError::Unreachable;
            problem = Some(if account {
                Problem::Refused
            } else {
                Problem::Unreachable
            });
            match error {
                LoginError::NotKept(_) => "the system does not hand out the account".into(),
                error => format!("the account cannot be used: {error:?}"),
            }
        } else if let Some(error) = error.downcast_ref::<reqwest::Error>() {
            problem = Some(Problem::Unreachable);
            if error.is_connect() {
                "no connection".into()
            } else if error.is_timeout() {
                "it became silent".into()
            } else {
                "the connection broke".into()
            }
        } else if error.is::<tokio::time::error::Elapsed>() {
            "no answer in time".into()
        } else {
            "unusable answer".into()
        };
        Self {
            error,
            reason,
            wait,
            begun: false,
            busy,
            account,
            problem,
        }
    }

    /// Somebody else is asked now, so tell the user about the account in another way.
    pub fn tell(&self) {
        let text = self.error.to_string();
        let mut news = NEWS.lock().unwrap();
        if self.account && news.last != text {
            *news = News {
                last: text,
                waits: true,
            };
        }
    }

    /// The answer has no words.
    pub fn empty() -> Self {
        Self::new("empty answer".into())
    }
}

impl Cloud {
    pub fn new(provider: Provider) -> Result<Self, Error> {
        let client = crate::web::client()
            .connect_timeout(Duration::from_secs(10))
            .read_timeout(Duration::from_secs(60))
            .build()?;
        let runtime = Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()?;
        if provider.plan && !provider.offers_plan() {
            // The account is only for its own service, and the key must not pay instead.
            return Err("this address does not take a ChatGPT account".into());
        }
        let service = provider.service();
        let path = match service.protocol() {
            Protocol::Chat => "chat/completions",
            Protocol::Responses => "responses",
        };
        let chat_url = format!("{}/{path}", provider.base_url.trim_end_matches('/'));
        Ok(Self {
            account: provider.plan.then(Account::usual).transpose()?,
            token: Mutex::default(),
            gate: Gate::to(&chat_url),
            provider,
            service,
            chat_url,
            client,
            runtime: Some(runtime),
        })
    }

    /// One whose account and address belong to a made-up service.
    #[cfg(test)]
    pub fn for_plan_test(provider: Provider, account: Account, address: String) -> Self {
        let mut cloud = Self::new(provider).unwrap();
        cloud.chat_url = format!("{address}/responses");
        cloud.provider.base_url = address;
        (cloud.account, cloud.gate) = (Some(account), None);
        cloud
    }

    #[cfg(test)]
    pub fn with_gate(mut self, gate: Gate) -> Self {
        self.gate = Some(gate);
        self
    }

    fn runtime(&self) -> &Runtime {
        self.runtime.as_ref().expect("it is there until the drop")
    }

    /// Some services repeat a wrong key in their error, which goes to the window and the log.
    fn hide_key(&self, error: Error) -> Error {
        let text = error.to_string();
        let hidden = self.without_key(&text);
        if hidden == text { error } else { hidden.into() }
    }

    fn without_key(&self, text: &str) -> String {
        let token = self.token.lock().unwrap();
        let secrets = [self.provider.api_key.as_str(), &token];
        let secrets = secrets.into_iter().filter(|secret| !secret.is_empty());
        secrets.fold(text.into(), |text, secret| text.replace(secret, "***"))
    }

    /// What pays for the next request. See [`Account::token`].
    async fn pay(&self, refused: Option<&str>) -> Result<Pay, Error> {
        let Some(account) = &self.account else {
            return Ok(Pay {
                key: self.provider.api_key.clone(),
                payer: KEYS.into(),
            });
        };
        let login = account.token(refused).await?;
        self.token.lock().unwrap().clone_from(&login.access_token);
        Ok(Pay {
            payer: account::payer(&login),
            key: login.access_token,
        })
    }

    /// Whether the model gets the pictures.
    fn shows(&self, messages: &[Message]) -> bool {
        let known = SIGHT.lock().unwrap();
        known
            .get(&self.provider.model)
            .is_none_or(|sight| sight.shows(&pictures(messages)))
    }

    fn body(&self, messages: &[Message], tools: &[Tool]) -> Value {
        self.body_for(messages, tools, self.shows(messages))
    }

    fn body_for(&self, messages: &[Message], tools: &[Tool], sees: bool) -> Value {
        if self.responses() {
            let fields = self.service.fields(&self.provider.setup());
            return responses::body(&self.provider.model, fields, messages, tools, sees);
        }
        let thinks = self.provider.thinks();
        let chat_only = thinks.chat_only && thinks.on;
        let mut history = Vec::new();
        // Pictures come after all results of one answer, and where this answer is.
        let (mut pictures, mut asked) = (Vec::new(), None);
        for (index, message) in messages.iter().enumerate() {
            let joined = message.joined && message.tool.is_some();
            if !joined {
                history.append(&mut pictures);
                asked = None;
            }
            if chat_only && message.role == Role::System {
                let content = format!(
                    "{}\n当前模型开启了思考，本轮无法调用工具。需要用工具或派活时请说明这个限制。",
                    message.content
                );
                history.push(json!({"role":"system", "content":content}));
            } else if let Some(call) = &message.tool {
                if chat_only {
                    // A different service may have made this call. Keep its history as text.
                    let content = format!(
                        "工具 {}：{}\n状态或结果：{}",
                        call.name,
                        call.arguments,
                        responses::seen(message)
                    );
                    history.push(json!({"role":"assistant","content":content}));
                    continue;
                }
                // It may come from another service, whose names this one need not accept.
                let id = format!("call{index:05}");
                let name = &call.name;
                let call = json!({"id":id,"type":"function","function":{"name":call.name,"arguments":call.arguments.to_string()}});
                // Not every service accepts two messages of the model in a row.
                let at = *asked.get_or_insert_with(|| {
                    if history
                        .last()
                        .is_none_or(|last| last["role"] != "assistant")
                    {
                        history.push(json!({"role":"assistant"}));
                    }
                    history.len() - 1
                });
                match &mut history[at]["tool_calls"] {
                    Value::Array(calls) => calls.push(call),
                    calls => *calls = json!([call]),
                }
                let shows = sees && !message.images.is_empty();
                let content = if shows {
                    message.content.clone()
                } else {
                    responses::seen(message)
                };
                history.push(json!({"role":"tool","tool_call_id":id,"content":content}));
                if shows {
                    // The result of a tool can only be a text here.
                    let text = format!("（工具 {name} 给出的图片，不是用户发的）");
                    let text = json!({"type":"text","text":text});
                    let image = |image: &Arc<Image>| json!({"type":"image_url","image_url":{"url":responses::address(image)}});
                    let content: Vec<_> = [text]
                        .into_iter()
                        .chain(message.images.iter().map(image))
                        .collect();
                    pictures.push(json!({"role":"user","content":content}));
                }
            } else {
                history.push(json!(message));
            }
        }
        history.append(&mut pictures);
        let mut body = json!({
            "model": self.provider.model,
            "messages": history,
            "stream": true,
        });
        let extra = self.provider.request_extra();
        if let (Value::Object(body), Value::Object(extra)) = (&mut body, extra) {
            for (key, value) in extra {
                if !matches!(
                    key.as_str(),
                    "tools" | "tool_choice" | "parallel_tool_calls" | "functions" | "function_call"
                ) {
                    body.entry(key).or_insert(value);
                }
            }
        }
        if !tools.is_empty() && !chat_only {
            let tool = |tool: &Tool| {
                json!({
                    "type": "function",
                    "function": {
                        "name": tool.name,
                        "description": tool.description,
                        "parameters": tool.parameters
                    }
                })
            };
            body["tools"] = tools.iter().map(tool).collect();
        }
        if thinking_rejected(&self.provider.model)
            && let Some(milder) = self.milder(&body)
        {
            return milder;
        }
        body
    }

    fn responses(&self) -> bool {
        self.service.protocol() == Protocol::Responses
    }

    fn milder(&self, body: &Value) -> Option<Value> {
        self.service.milder(&self.provider.setup(), body)
    }

    /// Wait until the next request may leave.
    async fn pass(&self, pay: &Pay, place: Place) -> Result<(), Error> {
        let Some(gate) = &self.gate else {
            return Ok(());
        };
        let name = &self.provider.name;
        let _waits = (place == Place::First).then(|| gate.wait_first());
        loop {
            if place == Place::Behind && gate.gives_way() {
                tokio::time::sleep(LETS_GO).await;
                continue;
            }
            match gate.turn(&pay.payer)? {
                Turn::Go => return Ok(()),
                Turn::Wait(left) => {
                    log::debug!("the next request to {name} waits {} ms", left.as_millis());
                    tokio::time::sleep(left).await;
                }
                Turn::Rest(left) => {
                    log::warn!(
                        "no request to {name} for {} s after its 429",
                        left.as_secs()
                    );
                    return Err(Refused {
                        status: StatusCode::TOO_MANY_REQUESTS,
                        detail: format!("(not asked again for {} s)", left.as_secs()),
                        wait: Some(left),
                        // Only the plan itself knows whether it was its limit.
                        trouble: (self.account.is_some() && plan_used_up())
                            .then_some(Trouble::UsedUp),
                    }
                    .into());
                }
            }
        }
    }

    async fn stream(
        &self,
        messages: &[Message],
        tools: &[Tool],
        cancel: &Cancel,
        place: Place,
        emit: &mut dyn FnMut(Delta),
    ) -> Result<(), Error> {
        let body = self.body(messages, tools);
        let shows =
            messages.iter().any(|message| !message.images.is_empty()) && self.shows(messages);
        let without = shows.then(|| self.body_for(messages, tools, false));
        let tools = body.get("tools").is_some();
        // Nobody hears those behind, and what they think helps them with the next step.
        let mut thinks_aloud = tools && place == Place::First && self.service.thinks_aloud(&body);
        let post = |body: &Value, key: &str| {
            let mut request = self.client.post(&self.chat_url).json(body);
            if !key.is_empty() {
                request = request.bearer_auth(key);
            }
            request.send()
        };
        let mut pay = self.pay(None).await?;
        self.pass(&pay, place).await?;
        let mut response = post(&body, &pay.key).await?;
        if response.status() == StatusCode::UNAUTHORIZED && self.account.is_some() {
            // Only a renewal can tell whether the session is over.
            pay = self.pay(Some(&pay.key)).await?;
            if cancel.cancelled() {
                return Ok(());
            }
            self.pass(&pay, place).await?;
            response = post(&body, &pay.key).await?;
        }
        if response.status() == StatusCode::BAD_REQUEST
            && let Some(milder) = self.milder(&body)
        {
            if cancel.cancelled() {
                return Ok(());
            }
            // Never retry this request again.
            self.pass(&pay, place).await?;
            response = post(&milder, &pay.key).await?;
            thinks_aloud = false;
            // A second rejection may be about the input, not the thinking option.
            if response.status().is_success()
                && REJECTED.lock().unwrap().insert(self.provider.model.clone())
            {
                log::warn!(
                    "{} returned HTTP 400 with thinking disabled; omitting the option for this model until exit",
                    self.provider.name
                );
            }
        }
        if shows && response.status().is_success() {
            let mut known = SIGHT.lock().unwrap();
            known.entry(self.provider.model.clone()).or_default().seen();
        }
        // The model may not be able to look at pictures. There is no common code for that.
        let status = response.status();
        if matches!(
            response.status().as_u16(),
            400 | 404 | 413 | 415 | 422 | 500
        ) && let Some(without) = without
        {
            if cancel.cancelled() {
                return Ok(());
            }
            self.pass(&pay, place).await?;
            response = post(&without, &pay.key).await?;
            if response.status().is_success() {
                let mut known = SIGHT.lock().unwrap();
                let sight = known.entry(self.provider.model.clone()).or_default();
                sight.refused(status, pictures(messages));
                log::warn!(
                    "{} answers {status} to pictures for {}{}",
                    self.provider.name,
                    self.provider.model,
                    if sight.blind {
                        ", so it gets none until exit"
                    } else {
                        ""
                    }
                );
            }
        }
        let mut response = self.accepted(response, &pay).await?;
        // Network chunks may split both a UTF-8 character and a line.
        let mut line = Vec::new();
        let mut calls: Vec<Pending> = Vec::new();
        let mut finished = false;
        // What it has said so far, as long as a call may still show that it was not for the user.
        let mut opening = thinks_aloud.then(String::new);
        let mut events = self.responses().then(responses::Reader::default);
        while let Some(bytes) = response.chunk().await? {
            for part in bytes.split_inclusive(|b| *b == b'\n') {
                if cancel.cancelled() {
                    return Ok(());
                }
                line.extend_from_slice(part);
                if !line.ends_with(b"\n") {
                    continue;
                }
                let data = std::str::from_utf8(&line)?
                    .strip_prefix("data:")
                    .map(str::trim);
                if let (Some(data), Some(events)) = (data, &mut events) {
                    match events.read(data, tools, emit) {
                        Ok(true) => {
                            account_works();
                            self.worked(&pay);
                            return Ok(());
                        }
                        Ok(false) => {}
                        Err(error) => return Err(self.broken_off(error, &pay)),
                    }
                } else if let Some(data) = data {
                    if data == "[DONE]" {
                        if calls.is_empty()
                            && let Some(text) = opening.take()
                        {
                            emit(Delta::Text(text));
                        }
                        let calls = calls.into_iter().enumerate();
                        let calls = calls.map(|(at, call)| call.finish(at));
                        for call in calls.collect::<Result<Vec<_>, _>>()? {
                            emit(Delta::Call(call));
                        }
                        self.worked(&pay);
                        return Ok(());
                    }
                    finished |= decode(data, tools, &mut calls, &mut |delta| match (
                        &mut opening,
                        delta,
                    ) {
                        (Some(opening), Delta::Text(text)) => opening.push_str(&text),
                        (_, delta) => emit(delta),
                    })?;
                    let long = |text: &mut String| text.chars().count() > OPENING;
                    if calls.is_empty()
                        && let Some(text) = opening.take_if(|text| finished || long(text))
                    {
                        emit(Delta::Text(text));
                    }
                }
                line.clear();
            }
        }
        if !finished || !calls.is_empty() || !line.is_empty() {
            return Err("incomplete answer stream".into());
        }
        self.worked(&pay);
        Ok(())
    }

    /// The response, or the error that the service gives instead.
    async fn accepted(
        &self,
        response: reqwest::Response,
        pay: &Pay,
    ) -> Result<reqwest::Response, Error> {
        let status = response.status();
        if status.is_success() {
            return Ok(response);
        }
        let wait = response.headers().get(RETRY_AFTER);
        let wait = wait.and_then(|after| time_until(after.to_str().ok()?.trim()));
        let number = response.headers().get("x-request-id");
        let number = number.and_then(|number| Some(number.to_str().ok()?.to_string()));
        let text = response.text().await.unwrap_or_default();
        let refusal = self.service.refusal(status.as_u16(), &text);
        let mut trouble = None;
        if self.account.is_some() {
            trouble = chatgpt::trouble(status.as_u16(), &chatgpt::code(&text));
            // OpenAI asks for it when something has to be looked into.
            let number =
                number.filter(|it| it.len() <= 80 && it.bytes().all(|b| b.is_ascii_graphic()));
            log::warn!("OpenAI refused the request {}", number.unwrap_or_default());
        }
        let (detail, later) = refusal.map_or((text, None), |it| (it.message, it.wait));
        Err(self.refused(pay, status, &detail, wait.or(later), trouble))
    }

    /// The answer is complete. Before that, the service can still say that there were too many requests.
    fn worked(&self, pay: &Pay) {
        if let Some(gate) = &self.gate {
            gate.accepted(&pay.payer);
        }
    }

    /// Remember how long the service wants to be left alone, and make an error of it.
    fn refused(
        &self,
        pay: &Pay,
        status: StatusCode,
        detail: &str,
        mut wait: Option<Duration>,
        trouble: Option<Trouble>,
    ) -> Error {
        let told = wait.is_some();
        if status == StatusCode::TOO_MANY_REQUESTS
            && let Some(rest) = self
                .gate
                .as_ref()
                .and_then(|gate| gate.refused(&pay.payer, wait))
        {
            wait = Some(rest);
        }
        if let Some(trouble) = trouble {
            if trouble == Trouble::UsedUp {
                USED_UP.store(true, Relaxed);
            }
            if !told && let Some(pause) = trouble.pause() {
                wait = Some(wait.unwrap_or_default().max(pause));
            }
        }
        Refused {
            status,
            // A part of the key could stay if this were cut first.
            detail: self.without_key(detail).chars().take(300).collect(),
            wait,
            trouble,
        }
        .into()
    }

    /// The limit of the plan can also come within an answer that the service has already accepted.
    fn broken_off(&self, error: Error, pay: &Pay) -> Error {
        let Some(broken) = error.downcast_ref::<Broken>() else {
            return error;
        };
        let trouble = chatgpt::trouble(200, &broken.code);
        let status = match (trouble, broken.code.as_str()) {
            (Some(Trouble::UsedUp), _) | (_, "rate_limit_exceeded") => {
                StatusCode::TOO_MANY_REQUESTS
            }
            (Some(Trouble::Unavailable), _) => StatusCode::SERVICE_UNAVAILABLE,
            (Some(Trouble::NotEligible), _) => StatusCode::FORBIDDEN,
            (Some(Trouble::LoginRefused), _) => StatusCode::UNAUTHORIZED,
            (None, _) => return self.without_key(&broken.to_string()).into(),
        };
        self.refused(pay, status, &broken.message, None, trouble)
    }

    /// The models, or None if the service does not take the token of the account.
    async fn list(&self, pay: &Pay, renewed: bool) -> Result<Option<Vec<String>>, Error> {
        let query = self.service.models(&self.provider.base_url, &pay.key);
        let mut request = self.client.get(query.url);
        for (name, value) in query.headers {
            request = request.header(name, value);
        }
        let response = request.send().await?;
        if response.status() == StatusCode::UNAUTHORIZED && self.account.is_some() && !renewed {
            return Ok(None);
        }
        let answer: Value = self.accepted(response, pay).await?.json().await?;
        self.worked(pay);
        Ok(Some(
            self.service.names(&answer).ok_or("no list of models")?,
        ))
    }

    /// The models that the service offers to this key.
    pub fn models(&self) -> Result<Vec<String>, Error> {
        self.runtime()
            .block_on(async {
                let limit = Duration::from_secs(15);
                let mut pay = self.pay(None).await?;
                self.pass(&pay, Place::First).await?;
                let mut names = tokio::time::timeout(limit, self.list(&pay, false)).await??;
                if names.is_none() {
                    // Like a question, see `stream`.
                    pay = self.pay(Some(&pay.key)).await?;
                    self.pass(&pay, Place::First).await?;
                    names = tokio::time::timeout(limit, self.list(&pay, true)).await??;
                }
                Ok(names.ok_or("no list of models")?)
            })
            .map_err(|error: Error| {
                let failure = Failure::new(error);
                let name = &self.provider.name;
                log::warn!("{name} does not tell its models: {}", failure.reason);
                self.hide_key(failure.error)
            })
    }

    #[cfg(test)]
    pub fn ask(
        &self,
        messages: &[Message],
        tools: &[Tool],
        cancel: &Cancel,
        emit: &mut dyn FnMut(Delta),
    ) -> Result<bool, Failure> {
        self.ask_at(Place::First, messages, tools, cancel, emit)
    }

    /// Ask the model, and return whether it said anything. However long it takes to its first word,
    /// that is no failure. A request ends at once when it is cancelled.
    pub fn ask_at(
        &self,
        place: Place,
        messages: &[Message],
        tools: &[Tool],
        cancel: &Cancel,
        emit: &mut dyn FnMut(Delta),
    ) -> Result<bool, Failure> {
        let begun = Cell::new(false);
        let mut emit = |delta| {
            // Nobody hears a line break, and another one may still give the answer.
            if !begun.get() && matches!(&delta, Delta::Text(text) if text.trim().is_empty()) {
                return;
            }
            begun.set(true);
            emit(delta);
        };
        let result = self.runtime().block_on(async {
            // Keep polling the same request, dropping it even if no headers or tokens arrive.
            let mut request =
                std::pin::pin!(self.stream(messages, tools, cancel, place, &mut emit));
            while !cancel.cancelled() {
                if let Ok(result) =
                    tokio::time::timeout(Duration::from_millis(20), request.as_mut()).await
                {
                    return result.map_err(Failure::new);
                }
            }
            Ok(())
        });
        match &result {
            Ok(()) if begun.get() => trouble::note(&self.provider, None),
            Err(failure) if failure.problem.is_some() => {
                trouble::note(&self.provider, failure.problem);
            }
            _ => {}
        }
        match result {
            Ok(()) => Ok(begun.get()),
            Err(failure) => Err(Failure {
                error: self.hide_key(failure.error),
                begun: begun.get(),
                ..failure
            }),
        }
    }
}

/// What `Retry-After` asks for: a number of seconds or a date. None if that is now.
fn time_until(after: &str) -> Option<Duration> {
    let time = match after.parse() {
        Ok(seconds) => Duration::from_secs(seconds),
        Err(_) => {
            let date = httpdate::parse_http_date(after).ok()?;
            date.duration_since(SystemTime::now()).ok()?
        }
    };
    (!time.is_zero()).then_some(time)
}

/// The most characters that wait to see whether a call follows them, for a model that writes down
/// its judgment before a call. Of 21 judgments in the tests, one was longer.
const OPENING: usize = 160;

/// Text can be played immediately. Keep the calls private until the complete stream has confirmed
/// them. Returns whether this is the end of the answer.
fn decode(
    data: &str,
    tools: bool,
    calls: &mut Vec<Pending>,
    emit: &mut dyn FnMut(Delta),
) -> Result<bool, Error> {
    let chunk: Value = serde_json::from_str(data)?;
    if let Some(message) = chunk["error"]["message"].as_str() {
        return Err(message.into());
    }
    let choice = &chunk["choices"][0];
    let delta = &choice["delta"];
    if let Some(text) = delta["content"].as_str().filter(|s| !s.is_empty()) {
        emit(Delta::Text(text.into()));
    }
    if !delta["tool_calls"].is_null() {
        for fragment in delta["tool_calls"].as_array().ok_or("invalid tool calls")? {
            if !tools {
                return Err("unexpected tool call".into());
            }
            let known = calls.iter().rposition(|call| call.continues(fragment));
            let at = known.unwrap_or_else(|| {
                calls.push(Pending::default());
                calls.len() - 1
            });
            calls[at].append(fragment)?;
        }
    }
    // Some services send an empty one, and some end a call like any other answer.
    let end = choice["finish_reason"].as_str().filter(|s| !s.is_empty());
    match end {
        Some("tool_calls") if calls.is_empty() => return Err("missing tool call".into()),
        Some("tool_calls" | "stop") => calls.iter_mut().for_each(|call| call.complete = true),
        // It is cut off, or the service has broken it off.
        Some(_) if !calls.is_empty() => return Err("incomplete tool call".into()),
        _ => {}
    }

    Ok(end.is_some())
}

#[derive(Default)]
struct Pending {
    index: Value,
    id: String,
    name: String,
    arguments: String,
    complete: bool,
}

impl Pending {
    /// Some services give all calls the same index, but each its own id.
    fn continues(&self, fragment: &Value) -> bool {
        let id = fragment["id"].as_str().unwrap_or_default();
        self.index == fragment["index"] && (id.is_empty() || id == self.id)
    }

    fn append(&mut self, fragment: &Value) -> Result<(), Error> {
        if self.complete || (!fragment["type"].is_null() && fragment["type"] != "function") {
            return Err("unexpected tool call fragment".into());
        }
        self.index = fragment["index"].clone();
        if let Some(id) = fragment["id"].as_str().filter(|id| !id.is_empty()) {
            self.id = id.into();
        }
        let function = &fragment["function"];
        for (field, target) in [
            (&function["name"], &mut self.name),
            (&function["arguments"], &mut self.arguments),
        ] {
            if !field.is_null() {
                target.push_str(field.as_str().ok_or("invalid tool call fragment")?)
            }
        }
        Ok(())
    }

    /// Once the stream has ended as it should. `at` is its place among the calls.
    fn finish(self, at: usize) -> Result<ToolCall, Error> {
        if self.name.is_empty() {
            return Err("invalid tool call".into());
        }
        let arguments = match self.arguments.trim() {
            // Many models leave them out when there are none.
            "" if self.complete => json!({}),
            text => serde_json::from_str(text)?,
        };
        if !arguments.is_object() {
            return Err("unexpected tool arguments".into());
        }
        // Not every service names its calls.
        let id = match self.id.trim() {
            "" => format!("call{at}"),
            _ => self.id,
        };
        Ok(ToolCall {
            id,
            name: self.name,
            arguments,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::{Read, Write},
        net::TcpListener,
        thread,
        time::Instant,
    };

    fn exchange(listener: &TcpListener, reply: &str) -> String {
        let (mut stream, _) = listener.accept().unwrap();
        let mut request = Vec::new();
        let mut buffer = [0; 4096];
        // A question ends with its JSON, and a request without a body with an empty line.
        while !(request.ends_with(b"}")
            || request.starts_with(b"GET") && request.ends_with(b"\r\n\r\n"))
        {
            let count = stream.read(&mut buffer).unwrap();
            assert_ne!(count, 0);
            request.extend(&buffer[..count]);
        }
        stream.write_all(reply.as_bytes()).unwrap();
        String::from_utf8(request).unwrap()
    }

    /// Answer one request with `reply`, and return the request.
    fn serve(reply: &'static str) -> (String, thread::JoinHandle<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/v1/", listener.local_addr().unwrap());
        let server = thread::spawn(move || exchange(&listener, reply));
        (url, server)
    }

    fn ask(base_url: String) -> (Result<(), Error>, String) {
        let provider = Provider {
            base_url,
            model: "m".into(),
            api_key: "key".into(),
            extra: json!({"thinking": {"type": "disabled"}}),
            ..Provider::default()
        };
        let messages = [Message {
            role: Role::User,
            tool: None,
            content: "你好".into(),
            images: Vec::new(),
            joined: false,
        }];
        let mut answer = String::new();
        let result =
            Cloud::new(provider)
                .unwrap()
                .ask(&messages, &[], &Cancel::default(), &mut |delta| {
                    let Delta::Text(text) = delta else {
                        panic!("unexpected call")
                    };
                    answer.push_str(&text);
                });
        (result.map(drop).map_err(|failure| failure.error), answer)
    }

    #[test]
    fn reads_a_streamed_answer() {
        let (url, server) = serve(
            "HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n: keep-alive\n\n\
             data: {\"choices\":[{\"delta\":{\"role\":\"assistant\",\"content\":null,\"tool_calls\":[]}}]}\n\n\
             data: {\"choices\":[{\"delta\":{\"content\":\"在\"}}]}\n\n\
             data: {\"choices\":[{\"delta\":{\"content\":\"呢\"}}]}\n\n\
             data: {\"choices\":[],\"usage\":{}}\n\ndata: [DONE]\n\n",
        );
        let (result, answer) = ask(url);
        result.unwrap();
        assert_eq!(answer, "在呢");
        let request = server.join().unwrap();
        assert!(request.starts_with("POST /v1/chat/completions "));
        assert!(request.contains("Bearer key"));
        assert!(!request.contains(r#""tools""#));
        assert!(request.contains(r#""thinking":{"type":"disabled"}"#));
    }

    #[test]
    fn reports_the_error_of_the_service() {
        let (url, server) = serve(
            "HTTP/1.1 401 Unauthorized\r\nConnection: close\r\n\r\n\
             {\"error\":{\"message\":\"bad key\"}}",
        );
        let (result, _) = ask(url);
        assert_eq!(result.unwrap_err().to_string(), "401 Unauthorized bad ***");
        server.join().unwrap();
    }

    #[test]
    fn an_answer_without_an_end_is_reported() {
        const WORD: &str = "HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n\
             data: {\"choices\":[{\"delta\":{\"content\":\"在\"}}]}\n\n";
        const END: &str = "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n";
        for (reply, complete) in [
            (WORD.to_string(), false),
            (format!("{WORD}{END}"), true),
            (format!("{WORD}data: [DONE]\n\n"), true),
        ] {
            let (url, server) = serve(reply.leak());
            let (result, answer) = ask(url);
            assert_eq!((result.is_ok(), answer.as_str()), (complete, "在"));
            server.join().unwrap();
        }
    }

    #[test]
    fn hides_a_key_at_the_place_where_a_long_error_is_cut() {
        const KEY: &str = "fake-key-0123456789";
        let detail = format!("{}{KEY} is wrong", "x".repeat(290));
        let reply = format!(
            "HTTP/1.1 401 Unauthorized\r\nConnection: close\r\n\r\n{}",
            json!({"error": {"message": detail}})
        );
        let (base_url, server) = serve(reply.leak());
        let provider = Provider {
            base_url,
            api_key: KEY.into(),
            ..Provider::default()
        };
        let cloud = Cloud::new(provider).unwrap();
        let result = cloud.ask(&[], &[], &Cancel::default(), &mut |_| ());
        let error = result.err().unwrap().error.to_string();
        assert!(!error.contains("fake"), "{error}");
        assert!(error.contains("***") && error.chars().count() < 330);
        server.join().unwrap();
    }

    #[test]
    fn lists_the_models_of_the_service() {
        let list = |reply| {
            let (base_url, server) = serve(reply);
            let provider = Provider {
                base_url,
                api_key: "key".into(),
                ..Provider::default()
            };
            let models = Cloud::new(provider).unwrap().models();
            (models, server.join().unwrap())
        };
        let (models, request) = list(
            "HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n\
             {\"object\":\"list\",\"data\":[{\"id\":\"b\"},{\"id\":\"a\"}]}",
        );
        assert_eq!(models.unwrap(), ["a", "b"]);
        assert!(request.starts_with("GET /v1/models "));
        assert!(request.contains("Bearer key"));

        let (models, _) = list(
            "HTTP/1.1 401 Unauthorized\r\nConnection: close\r\n\r\n\
             {\"error\":{\"message\":\"bad key\"}}",
        );
        assert_eq!(models.unwrap_err().to_string(), "401 Unauthorized bad ***");
    }

    const TASK: &str = concat!(
        "HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n",
        r#"data: {"choices":[{"delta":{"tool_calls":[{"index":0,"id":"job","type":"function","function":{"name":"run_task","arguments":"{\"task\":\"列出"}}]}}]}"#,
        "\n\n",
        r#"data: {"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"目录\"}"}}]}}]}"#,
        "\n\n",
        r#"data: {"choices":[{"delta":{},"finish_reason":"tool_calls"}]}"#,
        "\n\n",
        "data: [DONE]\n\n"
    );

    fn model(base_url: String) -> Cloud {
        Cloud::new(Provider {
            base_url,
            ..Provider::default()
        })
        .unwrap()
    }

    #[test]
    fn keeps_call_and_result_together_in_history() {
        let history = [Message {
            role: Role::Assistant,
            content: "answer".into(),
            tool: Some(ToolCall {
                id: "functions.run_task:0".into(),
                name: "run_task".into(),
                arguments: json!({"task": "read"}),
            }),
            images: Vec::new(),
            joined: false,
        }];
        let body = model(String::new()).body(&history, &[]);
        // Not the name that another service gave it, which this one may not accept.
        assert_eq!(body["messages"][0]["tool_calls"][0]["id"], "call00000");
        assert_eq!(
            body["messages"][1],
            json!({"role":"tool","tool_call_id":"call00000","content":"answer"})
        );
        assert!(body.get("tools").is_none());
    }

    #[test]
    fn puts_words_before_a_call_into_the_same_message() {
        let message = |content: &str, tool| Message {
            role: Role::Assistant,
            content: content.into(),
            tool,
            images: Vec::new(),
            joined: false,
        };
        let call = ToolCall {
            id: "a".into(),
            name: "weather".into(),
            arguments: json!({"city": "上海"}),
        };
        let history = [message("我看看", None), message("晴", Some(call))];
        let body = model(String::new()).body(&history, &[]);
        assert_eq!(body["messages"].as_array().unwrap().len(), 2);
        let asks = &body["messages"][0];
        assert_eq!(asks["content"], "我看看");
        let function = &asks["tool_calls"][0]["function"];
        assert_eq!(function["name"], "weather");
        assert_eq!(function["arguments"], r#"{"city":"上海"}"#);
    }

    #[test]
    fn a_model_that_cannot_see_is_asked_without_pictures() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base_url = format!("http://{}/v1/", listener.local_addr().unwrap());
        let server = thread::spawn(move || {
            let no = "HTTP/1.1 400 Bad Request\r\nConnection: close\r\n\r\n{}";
            let yes = "HTTP/1.1 200 OK\r\nConnection: close\r\n\r\ndata: {\"choices\":[{\"delta\":{\"content\":\"在\"}}]}\n\ndata: [DONE]\n\n";
            [no, yes, yes].map(|reply| exchange(&listener, reply))
        });
        let cloud = Cloud::new(Provider {
            base_url,
            model: "a blind one".into(),
            ..Provider::default()
        })
        .unwrap();
        let history = [Message {
            role: Role::Assistant,
            content: "shot".into(),
            tool: Some(ToolCall {
                id: String::new(),
                name: "look".into(),
                arguments: json!({}),
            }),
            images: vec![Arc::new(Image {
                mime: "image/png".into(),
                data: "AAAA".into(),
            })],
            joined: false,
        }];
        for _ in 0..2 {
            let result = cloud.ask(&history, &[], &Cancel::default(), &mut |_| ());
            assert!(result.is_ok_and(|said| said));
        }
        let requests = server.join().unwrap();
        assert!(requests[0].contains(r#""url":"data:image/png;base64,AAAA""#));
        for request in &requests[1..] {
            assert!(!request.contains("AAAA") && request.contains("看不了图"));
        }
    }

    #[test]
    fn trouble_with_one_picture_does_not_make_a_model_blind() {
        let of = |numbers: &[u64]| BTreeSet::from_iter(numbers.iter().copied());
        let (bad, busy) = (StatusCode::BAD_REQUEST, StatusCode::INTERNAL_SERVER_ERROR);
        // The service has failed for a moment.
        let mut sight = Sight::default();
        sight.refused(busy, of(&[1]));
        assert!(sight.shows(&of(&[1])));
        sight.seen();
        for _ in 0..3 {
            sight.refused(busy, of(&[1]));
        }
        assert!(sight.shows(&of(&[1])));
        // It has seen others, so it is these.
        sight.refused(bad, of(&[2]));
        sight.refused(bad, of(&[3]));
        assert!(sight.shows(&of(&[1])) && !sight.shows(&of(&[1, 2])));
        // Too many at once say nothing about the model.
        let mut sight = Sight::default();
        for number in 1..4 {
            sight.refused(StatusCode::PAYLOAD_TOO_LARGE, of(&[number]));
        }
        assert!(sight.shows(&of(&[9])));
        // One that has never seen anything, and refuses different pictures.
        let mut sight = Sight::default();
        sight.refused(bad, of(&[1]));
        assert!(!sight.shows(&of(&[1])) && sight.shows(&of(&[2])));
        sight.refused(bad, of(&[2]));
        assert!(!sight.shows(&of(&[3])));
    }

    #[test]
    fn the_calls_of_one_answer_stay_together() {
        let used = |name: &str, joined, seen: bool| Message {
            role: Role::Assistant,
            content: format!("<{name}>"),
            tool: Some(ToolCall {
                id: String::new(),
                name: name.into(),
                arguments: json!({}),
            }),
            images: Vec::from_iter(seen.then(|| {
                Arc::new(Image {
                    mime: "image/png".into(),
                    data: "AAAA".into(),
                })
            })),
            joined,
        };
        let history = [
            used("a", false, true),
            used("b", true, false),
            used("c", false, false),
        ];
        let provider = Provider {
            base_url: "http://127.0.0.1:1".into(),
            model: "together".into(),
            ..Provider::default()
        };
        let cloud = Cloud::new(provider).unwrap();
        let body = cloud.body_for(&history, &[], true);
        let sent = body["messages"].as_array().unwrap();
        let roles: Vec<_> = sent.iter().map(|it| it["role"].as_str().unwrap()).collect();
        assert_eq!(
            roles,
            ["assistant", "tool", "tool", "user", "assistant", "tool"]
        );
        assert_eq!(sent[0]["tool_calls"][1]["id"], sent[2]["tool_call_id"]);
        assert_eq!(sent[4]["tool_calls"].as_array().unwrap().len(), 1);
        let body = responses::body("m", json!({}), &history, &[], true);
        let kinds = body["input"].as_array().unwrap().iter();
        let kinds: Vec<_> = kinds.map(|it| it["type"].as_str().unwrap()).collect();
        let (call, output) = ("function_call", "function_call_output");
        assert_eq!(kinds, [call, call, output, output, call, output]);
    }

    fn tool(name: &str) -> Tool {
        Tool {
            name: name.into(),
            description: "what it does".into(),
            parameters: json!({"type": "object"}),
        }
    }

    #[test]
    fn delivers_several_calls_in_their_order() {
        let calls = |chunks: &[Value]| {
            let (mut calls, mut output) = (Vec::new(), Vec::new());
            for tool_calls in chunks {
                let chunk = json!({"choices": [{"delta": {"tool_calls": tool_calls}}]});
                decode(&chunk.to_string(), true, &mut calls, &mut |_| ()).unwrap();
            }
            let end = json!({"choices": [{"delta": {}, "finish_reason": "tool_calls"}]});
            decode(&end.to_string(), true, &mut calls, &mut |_| ()).unwrap();
            for call in calls {
                let call = call.finish(0).unwrap();
                output.push((call.id, call.name, call.arguments));
            }
            output
        };
        let expected = [
            ("a".into(), "time".into(), json!({})),
            ("b".into(), "weather".into(), json!({"city": "x"})),
        ];
        let begin = |index, id, name, arguments| json!({"index": index, "id": id, "function": {"name": name, "arguments": arguments}});
        // In parts, and each at once with the same index.
        let parts = [
            json!([
                begin(0, "a", "time", ""),
                begin(1, "b", "weather", "{\"city\"")
            ]),
            json!([{"index": 1, "function": {"arguments": ":\"x\"}"}}]),
        ];
        assert_eq!(calls(&parts), expected);
        let whole = [
            json!([begin(0, "a", "time", "{}")]),
            json!([begin(0, "b", "weather", "{\"city\":\"x\"}")]),
        ];
        assert_eq!(calls(&whole), expected);
    }

    #[test]
    fn requests_a_task_after_all_fragments_arrive() {
        let (url, server) = serve(TASK);
        let mut output = Vec::new();
        let result = model(url).ask(
            &[],
            &[tool("run_task"), tool("time")],
            &Cancel::default(),
            &mut |d| output.push(d),
        );
        assert!(result.is_ok_and(|begun| begun));
        assert_eq!(
            output,
            [Delta::Call(ToolCall {
                id: "job".into(),
                name: "run_task".into(),
                arguments: json!({"task": "列出目录"})
            })]
        );
        let request = server.join().unwrap();
        let body: Value = serde_json::from_str(request.split_once("\r\n\r\n").unwrap().1).unwrap();
        assert_eq!(body["tools"][0]["function"]["name"], "run_task");
        assert_eq!(
            body["tools"][1],
            json!({"type": "function", "function": {
                "name": "time", "description": "what it does", "parameters": {"type": "object"}
            }})
        );
    }

    #[test]
    fn disabled_or_truncated_calls_are_not_delivered() {
        for (reply, tools) in [
            (TASK, vec![]),
            (
                TASK.split_once("data: [DONE]").unwrap().0,
                vec![tool("run_task")],
            ),
        ] {
            let (url, server) = serve(reply);
            let result = model(url).ask(&[], &tools, &Cancel::default(), &mut |_| {
                panic!("unexpected call")
            });
            assert!(result.is_err());
            server.join().unwrap();
        }
    }

    #[test]
    fn claude_retries_without_thinking_and_remembers_the_model() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!(
            "http://{}/v1/chat/completions",
            listener.local_addr().unwrap()
        );
        let server = thread::spawn(move || {
            let bad = "HTTP/1.1 400 Bad Request\r\nConnection: close\r\n\r\n";
            let ok = "HTTP/1.1 200 OK\r\nConnection: close\r\n\r\ndata: [DONE]\n\n";
            [bad, ok, ok].map(|reply| {
                let request = exchange(&listener, reply);
                serde_json::from_str::<Value>(request.split_once("\r\n\r\n").unwrap().1).unwrap()
            })
        });
        let mut provider = nexus_settings::Config::default()
            .providers
            .remove("claude")
            .unwrap();
        provider.model = "claude-haiku-5-5-20261201".into();
        provider.thinking = Some(false);
        provider.extra = json!({"temperature":0.2});
        for _ in 0..2 {
            let mut cloud = Cloud::new(provider.clone()).unwrap();
            cloud.chat_url.clone_from(&url);
            assert!(
                cloud
                    .ask(&[], &[], &Cancel::default(), &mut |_| unreachable!())
                    .is_ok()
            );
        }
        let [mut first, second, next] = server.join().unwrap();
        assert_eq!(
            first.as_object_mut().unwrap().remove("thinking"),
            Some(json!({"type":"disabled"}))
        );
        assert_eq!(first["temperature"], 0.2);
        assert_eq!(first, second);
        assert_eq!(second, next);
        assert!(thinking_rejected(&provider.model));
        assert!(!thinking_rejected("claude-opus-5"));
    }

    #[test]
    fn claude_does_not_say_its_judgment_before_a_call() {
        const TEXT: &str = r#"data: {"choices":[{"delta":{"content":"WORDS"}}]}"#;
        const CALL: &str = r#"data: {"choices":[{"delta":{"tool_calls":[{"index":0,"id":"a","function":{"name":"run_task","arguments":"{}"}}]}}]}"#;
        const END: &str = r#"data: {"choices":[{"delta":{},"finish_reason":"stop"}]}"#;
        let long = "长".repeat(OPENING + 1);
        let said = |model: &str, words: &str, call: bool| {
            let mut lines = vec![TEXT.replace("WORDS", words)];
            lines.extend(call.then(|| CALL.into()));
            lines.extend([END.into(), "data: [DONE]".into()]);
            let head = "HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n";
            let reply = format!("{head}{}\n\n", lines.join("\n\n"));
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let url = format!("http://{}/v1", listener.local_addr().unwrap());
            let server = thread::spawn(move || exchange(&listener, &reply));
            let mut provider = nexus_settings::Config::default()
                .providers
                .remove("claude")
                .unwrap();
            provider.model = model.into();
            provider.thinking = Some(false);
            let mut cloud = Cloud::new(provider).unwrap();
            cloud.chat_url = format!("{url}/chat/completions");
            let tool = Tool {
                name: "run_task".into(),
                description: String::new(),
                parameters: json!({"type":"object"}),
            };
            let (mut text, mut calls) = (String::new(), 0);
            let begun = cloud
                .ask(&[], &[tool], &Cancel::default(), &mut |delta| match delta {
                    Delta::Text(more) => text.push_str(&more),
                    Delta::Call(_) => calls += 1,
                })
                .unwrap_or_else(|failure| panic!("{}", failure.error));
            assert!(begun);
            assert_eq!(calls, usize::from(call));
            server.join().unwrap();
            text
        };
        // Not the name of the test above, which has the service refuse the option for its model.
        let haiku = "claude-haiku-5-5";
        assert_eq!(said(haiku, "这是叫我办事。", true), "");
        assert_eq!(said(haiku, "在呢。", false), "在呢。");
        // A long answer does not wait for its end.
        assert_eq!(said(haiku, &long, true), long);
        // The others say nothing of the kind, so they are not held up.
        assert_eq!(said("claude-sonnet-5-6", "好，稍等。", true), "好，稍等。");
    }

    #[test]
    fn chat_only_thinking_neither_requests_nor_accepts_calls() {
        let history = [Message {
            role: Role::Assistant,
            content: "result".into(),
            tool: Some(ToolCall {
                id: "a".into(),
                name: "run_task".into(),
                arguments: json!({"task": "read"}),
            }),
            images: Vec::new(),
            joined: false,
        }];
        for key in ["deepseek", "openai"] {
            let mut provider = nexus_settings::Config::default()
                .providers
                .remove(key)
                .unwrap();
            provider.thinking = Some(true);
            let mut cloud = Cloud::new(provider).unwrap();
            let (url, server) = serve(TASK);
            cloud.chat_url = url;
            let result = cloud.ask(
                &history,
                &[tool("run_task")],
                &Cancel::default(),
                &mut |_| panic!("unexpected call"),
            );
            assert!(result.is_err());
            let request = server.join().unwrap();
            let body: Value =
                serde_json::from_str(request.split_once("\r\n\r\n").unwrap().1).unwrap();
            assert!(body.get("tools").is_none());
            assert!(body["messages"][0].get("tool_calls").is_none());
            assert!(
                body["messages"][0]["content"]
                    .as_str()
                    .unwrap()
                    .contains("read")
            );
            assert!(
                body["messages"][0]["content"]
                    .as_str()
                    .unwrap()
                    .contains("result")
            );
            if key == "deepseek" {
                assert_eq!(body["thinking"]["type"], "enabled");
            } else {
                assert_eq!(body["reasoning_effort"], "low");
            }
            cloud.provider.thinking = Some(false);
            assert!(cloud.body(&[], &[tool("run_task")])["tools"].is_array());
        }
    }

    #[test]
    fn cancellation_breaks_a_stalled_request() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let cloud = model(format!("http://{}", listener.local_addr().unwrap()));
        let cancel = Cancel::default();
        let signal = cancel.clone();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            let mut bytes = [0; 4096];
            assert!(stream.read(&mut bytes).unwrap() > 0);
            signal.cancel();
            match stream.read_to_end(&mut Vec::new()) {
                Ok(_) => (),
                Err(e) if e.kind() == std::io::ErrorKind::ConnectionReset => (),
                Err(e) => panic!("request still open: {e}"),
            }
        });
        let result = cloud.ask(&[], &[], &cancel, &mut |_| panic!("unexpected answer"));
        assert!(result.is_ok());
        server.join().unwrap();
    }

    #[test]
    fn unrelated_bad_requests_do_not_disable_the_preference() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!(
            "http://{}/v1/chat/completions",
            listener.local_addr().unwrap()
        );
        let server = thread::spawn(move || {
            for _ in 0..2 {
                exchange(
                    &listener,
                    "HTTP/1.1 400 Bad Request\r\nConnection: close\r\n\r\n",
                );
            }
        });
        let mut provider = nexus_settings::Config::default()
            .providers
            .remove("claude")
            .unwrap();
        provider.model = "claude-haiku-5-5-20261130".into();
        provider.thinking = Some(false);
        let mut cloud = Cloud::new(provider.clone()).unwrap();
        cloud.chat_url = url;
        assert!(
            cloud
                .ask(&[], &[], &Cancel::default(), &mut |_| unreachable!())
                .is_err()
        );
        server.join().unwrap();
        assert!(!thinking_rejected(&provider.model));
    }

    #[test]
    fn a_complete_call_counts_without_the_usual_end_or_name() {
        let ask = |arguments: &str, id: Value, end: Value| {
            let calls = json!([{"index": 0, "id": id, "type": "function",
                "function": {"name": "run_task", "arguments": arguments}}]);
            let call = json!({"choices": [{"delta": {"tool_calls": calls}, "finish_reason": end}]});
            let last = json!({"choices": [{"delta": {}, "finish_reason": end}]});
            let reply = format!(
                "HTTP/1.1 200 OK\r\nConnection: close\r\n\r\ndata: {call}\n\ndata: {last}\n\ndata: [DONE]\n\n"
            );
            let (url, server) = serve(reply.leak());
            let mut output = Vec::new();
            let tools = [tool("run_task")];
            let result = model(url).ask(&[], &tools, &Cancel::default(), &mut |delta| {
                output.push(delta)
            });
            server.join().unwrap();
            result
                .map(|_| output)
                .map_err(|failure| failure.error.to_string())
        };
        let whole = r#"{"task":"a"}"#;
        for (id, end) in [
            (json!("job"), json!("stop")),
            (json!("job"), json!("")),
            (json!("job"), json!(null)),
            (json!(null), json!("tool_calls")),
            (json!(""), json!("stop")),
        ] {
            let output = ask(whole, id.clone(), end.clone()).unwrap();
            let [Delta::Call(call)] = &output[..] else {
                panic!("{id} {end}: {output:?}");
            };
            assert_eq!(call.arguments, json!({"task": "a"}));
            assert!(!call.id.is_empty());
        }
        for (arguments, end) in [
            (whole, "length"),
            (whole, "content_filter"),
            (r#"{"task":"#, "stop"),
            // How DeepSeek ends an answer that it breaks off.
            (whole, "insufficient_system_resource"),
            // Perhaps the rest is missing.
            ("", ""),
        ] {
            assert!(ask(arguments, json!("job"), json!(end)).is_err(), "{end}");
        }
    }

    #[test]
    fn dropping_does_not_wait_for_the_system() {
        let cloud = model(String::new());
        let (send, begun) = std::sync::mpsc::channel();
        // Like a system that is slow to look up a name.
        cloud.runtime().spawn_blocking(move || {
            send.send(()).unwrap();
            thread::sleep(Duration::from_secs(3));
        });
        begun.recv().unwrap();
        let begin = Instant::now();
        drop(cloud);
        assert!(begin.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn requests_to_one_service_keep_their_distance() {
        const GAP: Duration = Duration::from_millis(400);
        let directory = std::env::temp_dir().join(format!("nexus-gap-{}", std::process::id()));
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/v1/", listener.local_addr().unwrap());
        let service = thread::spawn(move || {
            const OK: &str = "HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n\
                 data: {\"choices\":[{\"delta\":{\"content\":\"在\"},\"finish_reason\":\"stop\"}]}\n\n\
                 data: [DONE]\n\n";
            const LIST: &str = "HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n{\"data\":[]}";
            const BUSY: &str = "HTTP/1.1 429 Too Many Requests\r\nConnection: close\r\n\r\n";
            let mut times = Vec::new();
            for at in 0..5 {
                let (mut socket, _) = listener.accept().unwrap();
                times.push(Instant::now());
                let mut start = [0; 4];
                socket.read_exact(&mut start).unwrap();
                let list = &start == b"GET ";
                let mut rest = [0; 4096];
                let _ = socket.read(&mut rest);
                let reply = if at == 4 {
                    BUSY
                } else if list {
                    LIST
                } else {
                    OK
                };
                socket.write_all(reply.as_bytes()).unwrap();
            }
            (times, listener)
        });
        // Each has its own memory, like several programs.
        let cloud = || {
            let mut cloud = model(url.clone());
            cloud.gate = Some(Gate::for_test(directory.clone(), GAP));
            cloud
        };
        let ask = |cloud: Cloud| cloud.ask(&[], &[], &Cancel::default(), &mut |_| ());
        thread::scope(|scope| {
            for _ in 0..3 {
                scope.spawn(|| assert!(ask(cloud()).is_ok_and(|said| said)));
            }
            scope.spawn(|| cloud().models().unwrap());
        });
        assert!(ask(cloud()).is_err_and(|failure| failure.busy));
        let (times, listener) = service.join().unwrap();
        for pair in times.windows(2) {
            let gap = pair[1] - pair[0];
            assert!(gap + Duration::from_millis(100) > GAP, "{gap:?}");
        }
        // After the 429, nothing is sent at all.
        let failure = ask(cloud()).err().unwrap();
        assert!(failure.busy && failure.wait.unwrap() > Duration::from_secs(25));
        listener.set_nonblocking(true).unwrap();
        assert!(listener.accept().is_err());
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn what_the_user_waits_for_overtakes_the_background() {
        const GAP: Duration = Duration::from_millis(400);
        const OK: &str = "HTTP/1.1 200 OK\r\nConnection: close\r\n\r\ndata: {\"choices\":[{\"delta\":{\"content\":\"hi\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
        let directory = std::env::temp_dir().join(format!("nexus-place-{}", std::process::id()));
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let service = thread::spawn(move || {
            let mut order = Vec::new();
            for _ in 0..5 {
                let (mut socket, _) = listener.accept().unwrap();
                let mut request = [0; 8192];
                let size = socket.read(&mut request).unwrap();
                order.push(String::from_utf8_lossy(&request[..size]).contains("talk"));
                socket.write_all(OK.as_bytes()).unwrap();
            }
            order
        });
        // The conversation and the tasks have their own.
        let ask = |place, text: &str| {
            let mut cloud = model(url.clone());
            cloud.gate = Some(Gate::for_test(directory.clone(), GAP));
            let messages = [Message {
                role: Role::User,
                tool: None,
                content: text.into(),
                images: Vec::new(),
                joined: false,
            }];
            let asked = cloud.ask_at(place, &messages, &[], &Cancel::default(), &mut |_| ());
            assert!(asked.is_ok_and(|said| said));
        };
        let order = thread::scope(|scope| {
            ask(Place::Behind, "work");
            for _ in 0..3 {
                scope.spawn(|| ask(Place::Behind, "work"));
            }
            thread::sleep(GAP / 4);
            scope.spawn(|| ask(Place::First, "talk"));
            service.join().unwrap()
        });
        assert_eq!(order, [false, true, false, false, false]);
        std::fs::remove_dir_all(directory).unwrap();
    }
}
