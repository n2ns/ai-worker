//! The Responses API of OpenAI, which is the only one that works with the plan of an account.
//! [`crate::cloud`] sends the requests. <https://developers.openai.com/api/docs/guides/function-calling>

use nexus_core::{Delta, Error, Image, Message, Role, Tool, ToolCall};
use nexus_services::chatgpt::NAMESPACE;
use serde_json::{Value, json};
use std::{fmt, sync::Arc};

/// The question, with everything that was said before: the service keeps nothing of it. `fields` are
/// those of the service.
pub fn body(model: &str, fields: Value, messages: &[Message], tools: &[Tool], sees: bool) -> Value {
    // The results come after all calls of one answer.
    let (mut input, mut outputs) = (Vec::new(), Vec::new());
    for (index, message) in messages.iter().enumerate() {
        if !message.joined {
            input.append(&mut outputs);
        }
        if let Some(call) = &message.tool {
            // It may come from another service, whose names this one need not accept.
            let id = format!("call{index:05}");
            input.push(json!({
                "type": "function_call",
                "call_id": id,
                "namespace": NAMESPACE,
                "name": call.name,
                "arguments": call.arguments.to_string(),
            }));
            let output = if sees && !message.images.is_empty() {
                let text = json!({"type": "input_text", "text": message.content});
                let image = |image: &Arc<Image>| json!({"type": "input_image", "image_url": address(image)});
                [text]
                    .into_iter()
                    .chain(message.images.iter().map(image))
                    .collect()
            } else {
                Value::from(seen(message))
            };
            outputs.push(json!({
                "type": "function_call_output", "call_id": id, "output": output,
            }));
        } else {
            let role = match message.role {
                // It refuses the role "system".
                Role::System => "developer",
                Role::User => "user",
                Role::Assistant => "assistant",
            };
            input.push(json!({"role": role, "content": message.content}));
        }
    }
    input.append(&mut outputs);
    let mut body = json!({"model": model, "input": input, "store": false, "stream": true});
    if let (Value::Object(body), Value::Object(fields)) = (&mut body, fields) {
        body.extend(fields);
    }
    if !tools.is_empty() {
        let tool = |tool: &Tool| {
            json!({
                "type": "function",
                "name": tool.name,
                "description": tool.description,
                "parameters": tool.parameters,
                // Otherwise it changes the parameters so that all of them are required.
                "strict": false,
            })
        };
        body["tools"] = json!([{
            "type": "namespace",
            "name": NAMESPACE,
            "description": "What you can do for the user.",
            "tools": tools.iter().map(tool).collect::<Vec<_>>(),
        }]);
    }
    body
}

/// A picture within a request.
pub fn address(image: &Image) -> String {
    format!("data:{};base64,{}", image.mime, image.data)
}

/// The content for a model that cannot look at pictures.
pub fn seen(message: &Message) -> String {
    match message.images.len() {
        0 => message.content.clone(),
        count => format!(
            "{}\n（{count} 张图片没有给你，因为你看不了图）",
            message.content
        ),
    }
}

/// The service has ended an answer by itself. It says so within the stream.
#[derive(Debug)]
pub struct Broken {
    pub code: String,
    pub message: String,
}

impl fmt::Display for Broken {
    fn fmt(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
        write!(formatter, "{} {}", self.code, self.message)
    }
}

impl std::error::Error for Broken {}

/// Reads the events of one answer.
#[derive(Default)]
pub struct Reader {
    calls: Vec<ToolCall>,
}

impl Reader {
    /// Text can be played immediately. Keep the calls private until the service has confirmed the whole
    /// answer. Returns whether this is the end of it.
    pub fn read(
        &mut self,
        data: &str,
        tools: bool,
        emit: &mut dyn FnMut(Delta),
    ) -> Result<bool, Error> {
        let event: Value = serde_json::from_str(data)?;
        match event["type"].as_str().unwrap_or_default() {
            // Why it does not want to answer is also something to say.
            "response.output_text.delta" | "response.refusal.delta" => {
                if let Some(text) = event["delta"].as_str().filter(|text| !text.is_empty()) {
                    emit(Delta::Text(text.into()));
                }
            }
            "response.output_item.done" if event["item"]["type"] == "function_call" => {
                if !tools {
                    return Err("unexpected tool call".into());
                }
                self.calls.push(call(&event["item"], self.calls.len())?);
            }
            "response.completed" => {
                for call in self.calls.drain(..) {
                    emit(Delta::Call(call));
                }
                return Ok(true);
            }
            "response.failed" => return Err(broken(&event["response"]["error"]).into()),
            "error" => {
                let error = event.get("error").filter(|error| error.is_object());
                return Err(broken(error.unwrap_or(&event)).into());
            }
            "response.incomplete" => return Err("incomplete answer".into()),
            _ => {}
        }
        Ok(false)
    }
}

fn broken(error: &Value) -> Broken {
    let text = |name: &str| error[name].as_str().unwrap_or_default().into();
    Broken {
        code: text("code"),
        message: text("message"),
    }
}

fn call(item: &Value, at: usize) -> Result<ToolCall, Error> {
    let text = |name: &str| item[name].as_str().unwrap_or_default().trim();
    if text("name").is_empty() || text("status") == "incomplete" {
        return Err("invalid tool call".into());
    }
    let arguments = match text("arguments") {
        "" => json!({}),
        text => serde_json::from_str(text)?,
    };
    if !arguments.is_object() {
        return Err("unexpected tool arguments".into());
    }
    let id = match text("call_id") {
        "" => format!("call{at}"),
        id => id.into(),
    };
    Ok(ToolCall {
        id,
        name: text("name").into(),
        arguments,
    })
}
