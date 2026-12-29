//! A made-up service with a model on this computer.

use serde_json::{Value, json};
use std::{
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    sync::{Arc, Mutex},
    thread,
};

/// The next answer of the model.
pub enum Answer {
    Text(String),
    /// A tool with its arguments.
    Call(&'static str, Value),
}

pub struct Model {
    pub url: String,
    pub requests: Arc<Mutex<Vec<Value>>>,
}

impl Model {
    /// `answer` gets each request. It can take its time.
    pub fn start(answer: impl Fn(&Value) -> Answer + Send + Sync + 'static) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let requests = Arc::<Mutex<Vec<Value>>>::default();
        let (seen, answer) = (requests.clone(), Arc::new(answer));
        thread::spawn(move || {
            for stream in listener.incoming().map_while(Result::ok) {
                let (seen, answer) = (seen.clone(), answer.clone());
                thread::spawn(move || {
                    let Some((mut stream, request)) = read(stream) else {
                        return;
                    };
                    seen.lock().unwrap().push(request.clone());
                    let delta = match answer(&request) {
                        Answer::Text(text) => json!({"content": text}),
                        Answer::Call(name, arguments) => json!({"tool_calls": [{
                            "index": 0, "id": "call", "type": "function",
                            "function": {"name": name, "arguments": arguments.to_string()},
                        }]}),
                    };
                    let reason = if delta["content"].is_null() {
                        "tool_calls"
                    } else {
                        "stop"
                    };
                    let part = json!({"choices": [{"delta": delta, "finish_reason": reason}]});
                    let _ = write!(
                        stream,
                        "HTTP/1.1 200 OK\r\nConnection: close\r\n\r\ndata: {part}\n\ndata: [DONE]\n\n"
                    );
                });
            }
        });
        Self { url, requests }
    }
}

fn read(mut stream: TcpStream) -> Option<(TcpStream, Value)> {
    let (mut bytes, mut buffer) = (Vec::new(), [0; 4096]);
    loop {
        let count = stream.read(&mut buffer).ok().filter(|count| *count > 0)?;
        bytes.extend(&buffer[..count]);
        let Some(end) = bytes.windows(4).position(|part| part == b"\r\n\r\n") else {
            continue;
        };
        if let Ok(request) = serde_json::from_slice(&bytes[end + 4..]) {
            return Some((stream, request));
        }
    }
}
