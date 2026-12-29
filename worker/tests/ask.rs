//! In a program of its own, because the place of the settings counts for all of it.

#[path = "support/model.rs"]
mod model;

use model::{Answer, Model};
use nexus_worker::{Helpers, Work};
use serde_json::json;
use std::{env, fs, process};

#[test]
fn a_module_gets_an_answer_from_the_chat_model() {
    let folder = env::temp_dir().join(format!("nexus-worker-ask-{}", process::id()));
    fs::create_dir_all(&folder).unwrap();
    let settings = folder.join("config.json");
    // SAFETY: The only test here, and nothing else runs yet.
    unsafe { env::set_var("NEXUS_CONFIG", &settings) };
    let helpers = Helpers::new(&folder).unwrap();
    let none = helpers.ask("Be brief.", "Who is there?").unwrap_err();
    assert!(none.contains("聊天模型"), "{none}");

    let model = Model::start(|request| Answer::Text(request["model"].as_str().unwrap().into()));
    let wrong = Model::start(|_| Answer::Call("never", json!({})));
    let provider = |url: &str, model| json!({"name": model, "base_url": url, "model": model});
    // Its order is that of the conversation, and not that of the tasks.
    let all = json!({
        "order": ["chat", "work"],
        "providers": {"chat": provider(&model.url, "chats"), "work": provider(&wrong.url, "works")},
        "task_models": {"follow": false, "order": ["work"], "enabled": ["work"]},
    });
    fs::write(&settings, all.to_string()).unwrap();
    assert_eq!(helpers.ask("Be brief.", "Who is there?").unwrap(), "chats");
    let requests = model.requests.lock().unwrap();
    let messages = &requests[0]["messages"];
    let system = messages[0]["content"].as_str().unwrap();
    assert!(system.starts_with("Be brief."));
    assert_eq!(messages[1]["content"], "Who is there?");
    assert!(wrong.requests.lock().unwrap().is_empty());
    helpers.end();
    fs::remove_dir_all(folder).unwrap();
}
