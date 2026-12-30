//! The worker as the user runs it, with a made-up model, a made-up server with tools and a made-up Claude
//! Code.

use crate::support::{
    Asker, Dir, Host, Worker,
    model::{Answer, Model},
    until,
};
use serde_json::{Value, json};
use std::{
    env, fs,
    io::stdin,
    sync::atomic::{AtomicBool, Ordering},
};
#[cfg(unix)]
use std::{
    path::Path,
    process::{Command, Stdio},
    time::{Duration, Instant},
};

const COMMAND: &str = if cfg!(windows) { "PowerShell" } else { "Bash" };

/// The settings of a user with this model, and more of them.
fn settings(home: &Dir, address: &str, more: Value) {
    let folder = home.0.join("settings");
    fs::create_dir_all(&folder).unwrap();
    let provider = json!({"name": "Made up", "base_url": address, "model": "one"});
    let mut all = json!({"order": ["one"], "providers": {"one": provider}});
    all.as_object_mut()
        .unwrap()
        .extend(more.as_object().unwrap().clone());
    fs::write(folder.join("config.json"), all.to_string()).unwrap();
}

fn messages(request: &Value) -> &Vec<Value> {
    request["messages"].as_array().unwrap()
}

fn last(request: &Value) -> String {
    let last = messages(request).last().unwrap();
    last["content"].as_str().unwrap_or_default().into()
}

/// The results of the tools so far.
fn results(request: &Value) -> Vec<String> {
    let tools = messages(request).iter().filter(|it| it["role"] == "tool");
    tools
        .map(|it| it["content"].as_str().unwrap().into())
        .collect()
}

#[cfg(unix)]
fn runs(id: &str) -> bool {
    let mut command = Command::new("kill");
    command.args(["-0", id]).stderr(Stdio::null());
    command.status().unwrap().success()
}

#[test]
fn a_task_is_done_with_commands_and_files() {
    let (host, home) = (Host::start(), Dir::new());
    let asker = Asker::new(&host);
    let (first, second) = (home.0.join("first.txt"), home.0.join("second.txt"));
    let (one, two) = (first.clone(), second.clone());
    let model = Model::start(move |request| {
        let results = results(request);
        let command = if cfg!(windows) {
            format!(
                "(Get-Content '{}').ToUpper() | Set-Content '{}'",
                one.display(),
                two.display()
            )
        } else {
            format!("tr a-z A-Z <'{}' >'{}'", one.display(), two.display())
        };
        match results.len() {
            0 => Answer::Call("Write", json!({"file_path": one, "content": "moon\n"})),
            1 => Answer::Call(COMMAND, json!({"command": command})),
            2 => Answer::Call("Read", json!({"file_path": two})),
            _ => Answer::Text(format!("It says: {}", results[2])),
        }
    });
    settings(&home, &model.url, json!({}));
    let worker = Worker::real(&host.address, &home.0);
    until("the worker is online", || asker.online());

    let id = asker.assign("Write moon in capitals.");
    let report = asker.result_after(&id, "completed", 5)["report"].clone();
    assert!(report.as_str().unwrap().contains("MOON"), "{report}");
    assert_eq!(fs::read_to_string(first).unwrap(), "moon\n");
    assert_eq!(fs::read_to_string(second).unwrap().trim(), "MOON");
    assert_eq!(model.requests.lock().unwrap().len(), 4);
    assert_eq!(worker.count("moon") + worker.count("MOON"), 0);
}

#[test]
fn only_the_latest_tool_step_is_reported_after_reconnect() {
    use std::sync::Arc;

    let (host, home) = (Host::start(), Dir::new());
    let asker = Asker::new(&host);
    let way = crate::support::Way::to(host.address.clone());
    let next = Arc::new(AtomicBool::new(false));
    let finish = Arc::new(AtomicBool::new(false));
    let (resume, end) = (next.clone(), finish.clone());
    let model = Model::start(move |request| {
        match results(request).len() {
            0 => {}
            1 => until("the link is cut", || resume.load(Ordering::SeqCst)),
            2 => {}
            _ => {
                until("the latest step arrived", || end.load(Ordering::SeqCst));
                return Answer::Text("Finished.".into());
            }
        }
        Answer::Call("Glob", json!({"pattern": "private-file-pattern.*"}))
    });
    settings(&home, &model.url, json!({}));
    let worker = Worker::real(&way.address, &home.0);
    until("the worker is online", || asker.online());
    let id = asker.assign("Look for files.");
    let progress = |revision: u64, step: u64| {
        until("a progress report", || {
            let task = asker.task(&id);
            let dispatch = &task["dispatch"];
            if dispatch["revision"].as_u64().unwrap() < revision {
                return false;
            }
            assert_eq!(dispatch["revision"], revision);
            assert_eq!(dispatch["status"], "accepted");
            assert_eq!(dispatch["report"], format!("第 {step} 步，正在搜索文件"));
            true
        });
    };
    progress(2, 1);
    way.cut();
    worker.logs("cannot reach the Host");
    next.store(true, Ordering::SeqCst);
    until("both offline tools finished", || {
        model.requests.lock().unwrap().len() == 4
    });
    way.restore();
    progress(3, 3);
    finish.store(true, Ordering::SeqCst);
    let report = asker.result_after(&id, "completed", 4);
    assert_eq!(report["report"], "Finished.");
    assert_eq!(asker.told(&id), 1);
    assert_eq!(worker.count(&format!("{id} begins")), 1);
}

/// Makes `as_a_server` a server. It is an argument, because the program would leave the value of a variable
/// with the keys that the system keeps for the user.
const SERVER: &str = "speak-mcp";

/// Not a test, but a server with one tool, which speaks MCP.
#[test]
fn as_a_server() {
    if !env::args().any(|it| it == SERVER) {
        return;
    }
    for line in stdin().lines().map_while(Result::ok) {
        let Ok(message) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        let id = &message["id"];
        if id.is_null() {
            continue;
        }
        let params = &message["params"];
        let result = match message["method"].as_str().unwrap_or_default() {
            "initialize" => json!({
                "protocolVersion": params["protocolVersion"],
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "test", "version": "1"},
            }),
            "tools/list" => json!({"tools": [{
                "name": "weather", "description": "The weather in a place",
                "inputSchema": {"type": "object", "properties": {"place": {"type": "string"}}},
            }]}),
            "tools/call" => {
                let place = params["arguments"]["place"].as_str().unwrap();
                json!({"content": [{"type": "text", "text": format!("Snow in {place}")}]})
            }
            _ => {
                let error = json!({"code": -32601, "message": "unknown method"});
                println!("{}", json!({"jsonrpc": "2.0", "id": id, "error": error}));
                continue;
            }
        };
        println!("{}", json!({"jsonrpc": "2.0", "id": id, "result": result}));
    }
    std::process::exit(0);
}

#[test]
fn a_server_and_a_skill_help_with_a_task() {
    let (host, home) = (Host::start(), Dir::new());
    let asker = Asker::new(&host);
    let model = Model::start(|request| match results(request).pop() {
        Some(result) => Answer::Text(result),
        None if last(request).contains("weather") => {
            Answer::Call("test__weather", json!({"place": "Oslo"}))
        }
        None => Answer::Call("read_skill", json!({"name": "greeting"})),
    });
    settings(&home, &model.url, json!({}));
    let server = json!({
        "command": env::current_exe().unwrap(),
        "args": ["--exact", "helpers::as_a_server", SERVER, "--nocapture"],
    });
    let folder = home.0.join("settings");
    let servers = json!({"mcpServers": {"test": server}});
    fs::write(folder.join("mcp.json"), servers.to_string()).unwrap();
    let skill = folder.join("skills").join("greeting");
    fs::create_dir_all(&skill).unwrap();
    let text = "---\nname: greeting\ndescription: How to greet\n---\nBow three times.\n";
    fs::write(skill.join("SKILL.md"), text).unwrap();
    let _worker = Worker::real(&host.address, &home.0);
    until("the worker is online", || asker.online());

    let weather = asker.assign("How is the weather?");
    let greeting = asker.assign("How do I greet?");
    assert_eq!(
        asker.result_after(&weather, "completed", 3)["report"],
        "Snow in Oslo"
    );
    let report = asker.result_after(&greeting, "completed", 3)["report"].clone();
    assert!(report.as_str().unwrap().contains("Bow three times."));
}

#[test]
fn without_a_model_the_reason_comes_back() {
    let (host, home) = (Host::start(), Dir::new());
    let asker = Asker::new(&host);
    let _worker = Worker::real(&host.address, &home.0);
    until("the worker is online", || asker.online());
    let reason = |brief: &str| {
        let id = asker.assign(brief);
        let report = asker.result(&id, "failed")["report"].clone();
        println!("{report}");
        report.as_str().unwrap().to_owned()
    };
    assert!(reason("No model is set.").starts_with("还没有设好能用的干活模型"));

    // The settings count from the next task on. Nobody listens there.
    settings(&home, "http://127.0.0.1:1", json!({}));
    let why = reason("The model is away.");
    assert!(why.starts_with("模型没有给出能用的回答："), "{why}");
    assert!(why.contains("Made up one"), "{why}");
}

/// A command that writes down its own number and that of what it has started, and then takes long.
#[cfg(unix)]
fn long(file: &Path) -> Answer {
    let file = file.display();
    let command = format!("echo $$ >'{file}'; sleep 300 & echo $! >>'{file}'; wait");
    Answer::Call(COMMAND, json!({"command": command}))
}

#[cfg(unix)]
fn numbers(file: &Path) -> Vec<String> {
    let numbers = || fs::read_to_string(file).unwrap_or_default();
    until("the command runs", || numbers().lines().count() == 2);
    numbers().lines().map(String::from).collect()
}

#[cfg(unix)]
#[test]
fn a_command_ends_with_its_task_and_with_the_worker() {
    let (host, home) = (Host::start(), Dir::new());
    let asker = Asker::new(&host);
    let file = home.0.join("numbers");
    let place = file.clone();
    let model = Model::start(move |request| match results(request).len() {
        0 if last(request).contains("long") => long(&place),
        _ => Answer::Text("Done.".into()),
    });
    settings(&home, &model.url, json!({}));
    let worker = Worker::real(&host.address, &home.0);
    until("the worker is online", || asker.online());

    let cancelled = asker.assign("Take long.");
    let ids = numbers(&file);
    assert!(ids.iter().all(|id| runs(id)));
    asker
        .session
        .call("cancel_task", json!({"taskId": cancelled}))
        .unwrap();
    until("the command ends", || !ids.iter().any(|id| runs(id)));
    let next = asker.assign("Be quick.");
    asker.result(&next, "completed");
    assert_eq!(asker.task(&cancelled)["status"], "cancelled");

    fs::remove_file(&file).unwrap();
    let interrupted = asker.assign("Take long again.");
    let ids = numbers(&file);
    until("the command start was reported", || {
        asker.task(&interrupted)["dispatch"]["revision"] == 2
    });
    let begin = Instant::now();
    worker.end();
    assert!(begin.elapsed() < Duration::from_secs(4));
    assert!(!ids.iter().any(|id| runs(id)));
    assert_eq!(asker.task(&interrupted)["status"], "running");

    // It goes on where it was: the model sees what it has done, and the command does not run again.
    let _worker = Worker::real(&host.address, &home.0);
    asker.result_after(&interrupted, "completed", 3);
    let requests = model.requests.lock().unwrap();
    let request = requests.last().unwrap();
    assert_eq!(results(request).len(), 1);
    assert!(last(request).contains("上次做到一半"));
}

#[test]
fn a_task_asks_its_owner_and_hears_what_is_added() {
    static OPEN: AtomicBool = AtomicBool::new(false);
    let (host, home) = (Host::start(), Dir::new());
    let asker = Asker::new(&host);
    let model = Model::start(move |request| {
        let last = last(request);
        if last.contains("Paint") {
            // It also hears what has come before it has begun.
            Answer::Text("ASKING Red or blue?".into())
        } else if last.contains("blue") {
            Answer::Call("Glob", json!({"pattern": "*.none"}))
        } else if results(request).len() == 1 && !last.contains("large") {
            until("the addition is there", || OPEN.load(Ordering::SeqCst));
            Answer::Call("Glob", json!({"pattern": "*.none"}))
        } else {
            Answer::Text(last)
        }
    });
    settings(&home, &model.url, json!({}));
    let worker = Worker::real(&host.address, &home.0);
    until("the worker is online", || asker.online());

    let id = asker.assign("Paint it.");
    let question = asker.hears("Red or blue?");
    let task = asker.task(&id);
    assert_eq!(
        (&task["status"], &task["dispatch"]["status"]),
        (&json!("running"), &json!("blocked"))
    );
    let answer = json!({"messageId": question, "text": "blue"});
    asker.session.call("reply", answer).unwrap();
    until("it goes on", || {
        asker.task(&id)["dispatch"]["status"] == "accepted"
    });
    let send = |text: &str| {
        let args = json!({"to": "mr-six:worker", "text": text});
        asker.session.call("send", args).unwrap();
    };
    send("Make it large.");
    worker.logs(&format!("task {id} gets message"));
    until("both are given", || worker.count("gets message") == 2);
    OPEN.store(true, Ordering::SeqCst);
    let report = asker.result_after(&id, "completed", 6)["report"].clone();
    assert_eq!(report, "用户补充：Make it large.");

    // Nothing is open any more.
    send("And green.");
    asker.hears("没有你派来的、还没做完的任务");
}

/// It looks for its tools, gets the task and tells the result.
#[cfg(unix)]
const CLAUDE: &str = r#"#!/bin/sh
echo "$*" >>"$HOME/calls"
tool() { echo '{"type":"control_request","request_id":"'$1'","request":{"subtype":"mcp_message","message":{"id":1,"method":"tools/call","params":{"name":"'$1'","arguments":'"$2"'}}}}'; }
read -r hello
echo '{"type":"control_request","request_id":"t","request":{"subtype":"mcp_message","message":{"id":1,"method":"tools/list"}}}'
read -r tools; read -r task; echo "$task" >>"$HOME/got"
echo '{"type":"system","subtype":"init","permissionMode":"auto","session_id":"s1"}'
echo '{"type":"user","isReplay":true}'
echo '{"type":"assistant","message":{"content":[{"type":"tool_use","name":"Read","input":{"file_path":"sample.txt"}}]}}'
tool finish '{"done":true,"say":"It is done.","details":"Two files."}'
read -r end
echo '{"type":"result","subtype":"success","is_error":false,"result":"x"}'
"#;

#[cfg(unix)]
#[test]
fn claude_code_works_if_the_user_has_put_it_first() {
    use std::os::unix::fs::PermissionsExt;
    let (host, home) = (Host::start(), Dir::new());
    let asker = Asker::new(&host);
    let first = json!([{"id": "claude-code", "on": true}, {"id": "builtin", "on": true}]);
    settings(&home, "http://127.0.0.1:1", json!({"helpers": first}));
    let program = home.0.join("bin").join("claude");
    fs::create_dir_all(program.parent().unwrap()).unwrap();
    // Another process writes it, so that no program that starts meanwhile keeps it open.
    let mut write = Command::new("sh");
    write
        .args(["-c", r#"printf %s "$1" >"$0""#])
        .arg(&program)
        .arg(CLAUDE);
    assert!(write.status().unwrap().success());
    fs::set_permissions(&program, fs::Permissions::from_mode(0o700)).unwrap();
    let _worker = Worker::real(&host.address, &home.0);
    until("the worker is online", || asker.online());

    let id = asker.assign("Tidy up.");
    let report = asker.result_after(&id, "completed", 3)["report"].clone();
    assert_eq!(report, "It is done.\n\nTwo files.");
    let read = |name: &str| fs::read_to_string(home.0.join(name)).unwrap();
    assert!(read("got").contains("Tidy up."));
    assert!(read("calls").contains("mcp__nexus-worker__finish"));
}
