//! How Claude Code reaches the user: tools of Mr Six that Claude Code calls through its own
//! input and output, like those of a program that uses its SDK. So it needs neither a
//! port nor a password. The messages are those of the MCP, each inside a `control_request`.

use nexus_core::{Contact, Standing};
use serde_json::{Value, json};
use std::collections::VecDeque;

pub const SERVER: &str = "nexus-worker";
pub const TOOLS: [&str; 3] = ["ask_user", "report", "finish"];

const OVER: &str = "The task is over, and the user does not hear this. End your turn.";

/// Whether Claude Code calls one of these tools with this name.
pub fn is_own(tool: &str) -> bool {
    let name = tool
        .strip_prefix("mcp__")
        .and_then(|name| name.strip_prefix(SERVER));
    name.is_some_and(|name| name.starts_with("__"))
}

/// Whether this tool only tells the user something, so that nothing has been done with it.
pub fn only_tells(tool: &str) -> bool {
    is_own(tool) && !tool.ends_with("__ask_user")
}

/// What it says at the end of its work.
#[derive(Debug, PartialEq)]
pub struct Finish {
    pub done: bool,
    pub say: String,
    pub details: String,
}

struct Question {
    /// The number of the message around it, and its own.
    request: Value,
    id: Value,
    text: String,
}

#[derive(Default)]
pub struct Channel {
    /// It knows the tools, so it can get its task.
    pub ready: bool,
    pub finish: Option<Finish>,
    /// The user hears the first one now.
    questions: VecDeque<Question>,
}

impl Channel {
    /// The first message to Claude Code. Without it, it does not look for these tools.
    pub fn hello() -> Value {
        json!({"type": "control_request", "request_id": "hello", "request": {"subtype": "initialize", "hooks": null}})
    }

    pub fn asks(&self) -> bool {
        !self.questions.is_empty()
    }

    /// Whether the message is one of these. Its answer goes to `reply`, now or once the user has said
    /// something.
    pub fn take(
        &mut self,
        message: &Value,
        contact: &mut dyn Contact,
        reply: &mut dyn FnMut(Value),
    ) -> bool {
        let request = &message["request_id"];
        match message["type"].as_str() {
            Some("control_request") => {}
            Some("control_cancel_request") => {
                self.give_up(|question| question.request == *request, contact);
                return true;
            }
            Some("control_response") => return true,
            _ => return false,
        }
        let body = &message["request"];
        if body["subtype"] != "mcp_message" {
            let subtype = body["subtype"].as_str().unwrap_or_default();
            log::warn!("Claude Code asks for something unknown: {subtype}");
            reply(json!({"type": "control_response", "response": {
                "subtype": "error", "request_id": request, "error": "not supported"
            }}));
            return true;
        }
        let call = &body["message"];
        let id = &call["id"];
        let result = match call["method"].as_str().unwrap_or_default() {
            "initialize" => json!({
                "protocolVersion": call["params"]["protocolVersion"],
                "capabilities": {"tools": {}},
                "serverInfo": {"name": SERVER, "version": env!("CARGO_PKG_VERSION")},
            }),
            "tools/list" => {
                self.ready = true;
                json!({"tools": tools()})
            }
            "tools/call" => {
                let input = &call["params"]["arguments"];
                let name = call["params"]["name"].as_str().unwrap_or_default();
                match self.call(name, input, contact) {
                    Some(result) => result,
                    None => {
                        self.questions.push_back(Question {
                            request: request.clone(),
                            id: id.clone(),
                            text: text(input, "question"),
                        });
                        if self.questions.len() == 1 {
                            self.ask(contact);
                        }
                        return true;
                    }
                }
            }
            "ping" => json!({}),
            "notifications/cancelled" => {
                let gone = &call["params"]["requestId"];
                self.give_up(|question| !gone.is_null() && question.id == *gone, contact);
                json!({})
            }
            // Nobody waits for the answer to a notification, but the message around it needs one.
            method if method.starts_with("notifications/") => json!({}),
            method => {
                log::warn!("Claude Code uses the unknown MCP method {method}");
                let error = json!({"code": -32601, "message": "unknown method"});
                reply(around(
                    request,
                    json!({"jsonrpc": "2.0", "id": id, "error": error}),
                ));
                return true;
            }
        };
        reply(answer(request, id, result));
        true
    }

    /// Claude Code does not wait for the answer to such a question any more.
    fn give_up(&mut self, gone: impl Fn(&Question) -> bool, contact: &mut dyn Contact) {
        let first = self.questions.front().is_some_and(&gone);
        self.questions.retain(|question| !gone(question));
        if first {
            self.ask(contact);
        }
    }

    /// The result of a tool, or none if it waits for the user.
    fn call(&mut self, name: &str, input: &Value, contact: &mut dyn Contact) -> Option<Value> {
        let field = |name| text(input, name);
        Some(match name {
            "ask_user" if self.finish.is_some() => says(OVER, true),
            "ask_user" if field("question").is_empty() => says("The question is missing.", true),
            "ask_user" => return None,
            "report" => {
                let text = field("text");
                // The last progress is the question, as long as it waits for the user.
                if !text.is_empty() && !self.asks() {
                    contact.progress(text);
                }
                says("Shown.", false)
            }
            // The first one is the result. A hook can make it go on after that.
            "finish" if self.finish.is_some() => says("The user has the result already.", false),
            "finish" if field("say").is_empty() => says("The text to say is missing.", true),
            "finish" => {
                self.finish = Some(Finish {
                    done: input["done"].as_bool().unwrap_or(true),
                    // He does not read out several lines.
                    say: field("say")
                        .split_whitespace()
                        .collect::<Vec<_>>()
                        .join(" "),
                    details: field("details"),
                });
                says("The user gets it. End your turn now.", false)
            }
            _ => says("There is no such tool.", true),
        })
    }

    /// Hand the words of the user to the question that waits for them, if there is one.
    pub fn answer(
        &mut self,
        words: &str,
        contact: &mut dyn Contact,
        reply: &mut dyn FnMut(Value),
    ) -> bool {
        let Some(question) = self.questions.pop_front() else {
            return false;
        };
        reply(answer(&question.request, &question.id, says(words, false)));
        self.ask(contact);
        true
    }

    /// Nobody listens any more.
    pub fn close(&mut self, reply: &mut dyn FnMut(Value)) {
        for question in self.questions.drain(..) {
            reply(answer(&question.request, &question.id, says(OVER, true)));
        }
    }

    fn ask(&self, contact: &mut dyn Contact) {
        match self.questions.front() {
            Some(question) => {
                // Two questions in a row are two reasons to speak.
                contact.stands(Standing::Working);
                contact.progress(question.text.clone());
                contact.stands(Standing::Asking);
            }
            None => contact.stands(Standing::Working),
        }
    }
}

fn text(input: &Value, name: &str) -> String {
    input[name].as_str().unwrap_or_default().trim().into()
}

fn says(text: &str, wrong: bool) -> Value {
    json!({"content": [{"type": "text", "text": text}], "isError": wrong})
}

fn answer(request: &Value, id: &Value, result: Value) -> Value {
    let id = if id.is_null() { &json!(0) } else { id };
    around(
        request,
        json!({"jsonrpc": "2.0", "id": id, "result": result}),
    )
}

fn around(request: &Value, message: Value) -> Value {
    json!({"type": "control_response", "response": {
        "subtype": "success", "request_id": request, "response": {"mcp_response": message}
    }})
}

fn tools() -> Value {
    let tool = |name: &str, description: &str, properties: Value, required: &[&str]| {
        json!({
            "name": name,
            "description": description,
            "inputSchema": {"type": "object", "properties": properties, "required": required},
            // They only talk with the user, and are there from the start instead of after a search.
            "annotations": {"readOnlyHint": true, "destructiveHint": false, "openWorldHint": false},
            "_meta": {"anthropic/alwaysLoad": true},
        })
    };
    json!([
        tool(
            TOOLS[0],
            "Ask the user one question aloud and wait for the answer, however long it takes. Only for what nobody but the user can decide.",
            json!({"question": {"type": "string", "description": "One short spoken question in Chinese that is clear without the context, with the choices if there are some."}}),
            &["question"],
        ),
        tool(
            TOOLS[1],
            "Show the user what you are doing now.",
            json!({"text": {"type": "string", "description": "One short sentence in Chinese."}}),
            &["text"],
        ),
        tool(
            TOOLS[2],
            "Tell the user the result of the task. The last thing that you do.",
            json!({
                "done": {"type": "boolean", "description": "Whether what the user wanted was achieved."},
                "say": {"type": "string", "description": "The result, or why there is none: exactly one sentence of spoken Chinese, at most 60 characters, without a line break. What matters most comes first. Everything else goes to `details`, because a longer text is not read out."},
                "details": {"type": "string", "description": "What the user may want to read later: changed files, checks and their results, what is not done. Empty if there is nothing more."}
            }),
            &["done", "say"],
        ),
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct User(Vec<String>);
    impl Contact for User {
        fn progress(&mut self, text: String) {
            self.0.push(text);
        }
        fn stands(&mut self, standing: Standing) {
            self.0.push(format!("{standing:?}"));
        }
    }

    fn mcp(request: &str, method: &str, params: Value) -> Value {
        let message = json!({"jsonrpc": "2.0", "id": 7, "method": method, "params": params});
        json!({"type": "control_request", "request_id": request, "request": {
            "subtype": "mcp_message", "server_name": SERVER, "message": message
        }})
    }

    fn tool(request: &str, name: &str, input: Value) -> Value {
        mcp(
            request,
            "tools/call",
            json!({"name": name, "arguments": input}),
        )
    }

    #[test]
    fn questions_wait_for_the_user_one_after_the_other() {
        let (mut channel, mut user, mut sent) = (Channel::default(), User::default(), Vec::new());
        let mut reply = |value| sent.push(value);
        let ask = |request, text| tool(request, "ask_user", json!({"question": text}));
        for message in [ask("a", "red?"), ask("b", "big?"), ask("c", "gone?")] {
            assert!(channel.take(&message, &mut user, &mut reply));
        }
        // It works on meanwhile, but the user still hears the question.
        let report = tool("r", "report", json!({"text": "checking"}));
        assert!(channel.take(&report, &mut user, &mut |_| ()));
        let cancel = json!({"type": "control_cancel_request", "request_id": "c"});
        assert!(channel.take(&cancel, &mut user, &mut reply));
        assert_eq!(user.0, ["Working", "red?", "Asking"]);
        assert!(channel.answer("yes", &mut user, &mut reply));
        assert_eq!(user.0[3..], ["Working", "big?", "Asking"]);
        assert!(channel.answer("no", &mut user, &mut reply) && !channel.asks());
        assert_eq!(user.0.last().unwrap(), "Working");
        assert!(!channel.answer("more", &mut user, &mut reply));
        let given: Vec<_> = sent
            .iter()
            .map(|value| {
                let response = &value["response"];
                let result = &response["response"]["mcp_response"];
                assert_eq!(result["id"], 7);
                (
                    &response["request_id"],
                    &result["result"]["content"][0]["text"],
                )
            })
            .collect();
        assert_eq!(
            given,
            [(&json!("a"), &json!("yes")), (&json!("b"), &json!("no"))]
        );
    }

    #[test]
    fn answers_whatever_claude_code_sends() {
        let (mut channel, mut user, mut sent) = (Channel::default(), User::default(), Vec::new());
        let messages = [
            mcp("1", "initialize", json!({"protocolVersion": "2025-11-25"})),
            mcp("2", "notifications/initialized", Value::Null),
            mcp("3", "tools/list", Value::Null),
            mcp("4", "prompts/list", Value::Null),
            tool("5", "report", json!({"text": "checking"})),
            tool(
                "6",
                "finish",
                json!({"done": false, "say": "no", "details": "why"}),
            ),
            tool("7", "ask_user", json!({})),
            json!({"type": "control_request", "request_id": "8", "request": {"subtype": "other"}}),
        ];
        for message in &messages {
            assert!(channel.take(message, &mut user, &mut |value| sent.push(value)));
        }
        assert_eq!(sent.len(), messages.len());
        for (sent, message) in sent.iter().zip(&messages) {
            assert_eq!(sent["response"]["request_id"], message["request_id"]);
        }
        let result = |at: usize| &sent[at]["response"]["response"]["mcp_response"];
        assert_eq!(result(0)["result"]["protocolVersion"], "2025-11-25");
        let names = result(2)["result"]["tools"].as_array().unwrap().iter();
        assert!(names.map(|tool| &tool["name"]).eq(TOOLS.iter()));
        assert_eq!(result(3)["error"]["code"], -32601);
        assert_eq!(result(6)["result"]["isError"], true);
        assert_eq!(sent[7]["response"]["subtype"], "error");
        assert!(channel.ready && !channel.asks());
        assert_eq!(user.0, ["checking"]);
        let finish = channel.finish.unwrap();
        assert_eq!(
            (finish.done, &*finish.say, &*finish.details),
            (false, "no", "why")
        );
        let other = json!({"type": "assistant"});
        assert!(!Channel::default().take(&other, &mut user, &mut |_| ()));
    }

    /// The user would only hear that there is a result if it had several lines.
    #[test]
    fn what_he_says_in_the_end_is_one_line() {
        let say = "脸书上没有新的留言，也没有新的消息，最近的一条还是上个星期三的那条生日祝福。\n通知里有两条好友推荐和一条群组动态，都不用回复。\r\n\n我只看了看，没有点赞也没有回复，标签页已经关掉了。";
        let mut channel = Channel::default();
        let call = tool("1", "finish", json!({"done": true, "say": say}));
        channel.take(&call, &mut User::default(), &mut |_| {});
        let said = channel.finish.unwrap().say;
        assert_eq!(said.lines().count(), 1);
        assert!(said.contains("祝福。 通知里") && said.ends_with("关掉了。"));
    }

    /// What the user says next is not for a question that Claude Code has given up.
    #[test]
    fn a_question_that_is_given_up_does_not_wait() {
        let (mut channel, mut user, mut sent) = (Channel::default(), User::default(), Vec::new());
        let ask = |request: &str, id: u32| {
            let mut call = tool(request, "ask_user", json!({"question": request}));
            call["request"]["message"]["id"] = json!(id);
            call
        };
        let gone = |params| mcp("n", "notifications/cancelled", params);
        for message in [
            ask("red?", 1),
            ask("big?", 2),
            gone(json!({"reason": "it does not say which"})),
            gone(json!({"requestId": 1, "reason": "timeout"})),
        ] {
            assert!(channel.take(&message, &mut user, &mut |value| sent.push(value)));
        }
        let heard = ["Working", "red?", "Asking", "Working", "big?", "Asking"];
        assert_eq!(user.0, heard);
        assert!(channel.answer("yes", &mut user, &mut |value| sent.push(value)));
        assert!(!channel.asks());
        let answered = sent.iter().map(|value| &value["response"]["request_id"]);
        assert!(answered.eq(["n", "n", "big?"]));
    }
}
