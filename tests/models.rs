//! Switching models from chat, falling back when a model fails, and the
//! `session_status` tool, end to end: the gateway, the embedded daemon, and
//! a fake chat-completions endpoint that serves every model (each request
//! names the model it is for).
//!
//! Like `slice.rs`, this file holds one test: the daemon installs its
//! SIGTERM handler in the process, and the test signals it to stop.

use async_trait::async_trait;
use serde_json::{Value, json};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::Duration;
use tempfile::TempDir;
use xshell_gateway::config::Config;
use xshell_gateway::directory::Directory;
use xshell_gateway::gateway::{Gateway, Inbound, Service, Transport};
use xshell_gateway::models::Models;
use xshell_gateway::schedule::ScheduleStore;

const ALICE: i64 = 1001;
const PAT: i64 = 1003;
const REPLY_TIMEOUT: Duration = Duration::from_secs(30);

struct FakeChat {
    inbound: tokio::sync::Mutex<tokio::sync::mpsc::UnboundedReceiver<Inbound>>,
    sent: Mutex<mpsc::Sender<(i64, String)>>,
}

#[async_trait]
impl Transport for FakeChat {
    fn service(&self) -> Service {
        Service::Telegram
    }

    async fn receive(&self) -> anyhow::Result<Vec<Inbound>> {
        match self.inbound.lock().await.recv().await {
            Some(message) => Ok(vec![message]),
            None => std::future::pending().await,
        }
    }

    async fn send(&self, chat: &str, text: &str) -> anyhow::Result<()> {
        let _ = self
            .sent
            .lock()
            .unwrap()
            .send((chat.parse().unwrap(), text.to_owned()));
        Ok(())
    }
}

/// A chat-completions endpoint that gives `responses`, a status and a body
/// each, in order, and keeps each request body.
fn fake_model(responses: Vec<(u16, String)>) -> (String, Arc<Mutex<Vec<Value>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let requests = Arc::new(Mutex::new(Vec::new()));
    let recorded = Arc::clone(&requests);
    thread::spawn(move || {
        for (status, body) in responses {
            let (mut socket, _) = listener.accept().unwrap();
            let mut request = Vec::new();
            let mut buffer = [0_u8; 8192];
            let header_end = loop {
                let count = socket.read(&mut buffer).unwrap();
                request.extend_from_slice(&buffer[..count]);
                if let Some(index) = request.windows(4).position(|bytes| bytes == b"\r\n\r\n") {
                    break index + 4;
                }
            };
            let headers = String::from_utf8_lossy(&request[..header_end]).to_ascii_lowercase();
            let length = headers
                .lines()
                .find_map(|line| line.strip_prefix("content-length:"))
                .and_then(|value| value.trim().parse::<usize>().ok())
                .unwrap_or(0);
            while request.len() - header_end < length {
                let count = socket.read(&mut buffer).unwrap();
                request.extend_from_slice(&buffer[..count]);
            }
            recorded
                .lock()
                .unwrap()
                .push(serde_json::from_slice(&request[header_end..]).unwrap());
            let kind = match status {
                200 => "text/event-stream",
                _ => "application/json",
            };
            let response = format!(
                "HTTP/1.1 {status} X\r\nContent-Type: {kind}\r\nContent-Length: {}\r\n\
Connection: close\r\n\r\n{body}",
                body.len()
            );
            socket.write_all(response.as_bytes()).unwrap();
        }
    });
    (format!("http://{address}"), requests)
}

fn says(content: &str) -> (u16, String) {
    let chunk = json!({"choices": [{"delta": {"content": content}}]});
    (200, format!("data: {chunk}\n\ndata: [DONE]\n\n"))
}

/// `says`, and the provider counts `prompt_tokens` in the request.
fn says_counted(content: &str, prompt_tokens: u64) -> (u16, String) {
    let chunk = json!({"choices": [{"delta": {"content": content}}]});
    let usage =
        json!({"choices": [], "usage": {"prompt_tokens": prompt_tokens, "completion_tokens": 5}});
    (
        200,
        format!("data: {chunk}\n\ndata: {usage}\n\ndata: [DONE]\n\n"),
    )
}

fn calls(name: &str) -> (u16, String) {
    calls_with(name, json!({}))
}

fn calls_with(name: &str, arguments: Value) -> (u16, String) {
    let chunk = json!({"choices": [{"delta": {"tool_calls": [{
        "index": 0,
        "id": "call_1",
        "function": {"name": name, "arguments": arguments.to_string()},
    }]}}]});
    (200, format!("data: {chunk}\n\ndata: [DONE]\n\n"))
}

/// The names of the tools `request` offers.
fn offered(request: &Value) -> Vec<String> {
    request["tools"]
        .as_array()
        .map(|tools| {
            tools
                .iter()
                .filter_map(|tool| tool["function"]["name"].as_str())
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

/// A refusal xshell does not retry, so the turn fails at once.
fn refuses() -> (u16, String) {
    (
        400,
        json!({"error": {"message": "model is unavailable"}}).to_string(),
    )
}

/// The text of every message in `request`, in order.
fn conversation(request: &Value) -> Vec<String> {
    request["messages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|message| message["content"].as_str().unwrap_or_default().to_owned())
        .collect()
}

#[test]
fn a_user_switches_models_keeping_the_conversation_and_a_fallback_says_so() {
    let temporary = TempDir::new().unwrap();
    let root = temporary.path().canonicalize().unwrap();
    let workspace = root.join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::write(workspace.join("SOUL.md"), "You are Sybil.\n").unwrap();

    let (base_url, requests) = fake_model(vec![
        // Alice's first turn, on her first model.
        says("Hi from big."),
        // After `!model small`.
        says("You said hello."),
        // After `!model big`: big is down, and small answers instead.
        refuses(),
        says("Here, from small."),
        // Back on big, which asks which model it is.
        calls("session_status"),
        says("I'm big."),
        // Big asks for a tool, then fails: not tried again elsewhere. (Were
        // it tried again, small would take the next response, and the test
        // would see small's requests grow.)
        calls("memory_list"),
        refuses(),
        // Big hands a task to a read-only subagent, which runs on small.
        calls_with(
            "delegate_task",
            json!({"task": "List the user's notes.", "tools": "read_only"}),
        ),
        says_counted("There are no notes.", 777),
        says_counted("You haven't saved anything yet.", 54_321),
        // And one that may act, which runs on solo.
        calls_with(
            "delegate_task",
            json!({"task": "Save that the user likes tea.", "tools": "inherit"}),
        ),
        says("Saved."),
        says("Noted."),
    ]);
    let config: Config = toml::from_str(&format!(
        r#"
workspace = "{workspace}"
state_directory = "{state}"
default_models = ["big", "small"]

[models.big]
provider = "openai"
model = "big-1"
base_url = "{base_url}"
context_tokens = 100000
fallback = "small"
subagent_model = "small"
tool_model = "solo"

[models.small]
provider = "openai"
model = "small-1"
base_url = "{base_url}"
context_tokens = 8000

[models.solo]
provider = "openai"
model = "solo-1"
base_url = "{base_url}"

[[users]]
name = "alice"
telegram_id = {ALICE}

[[users]]
name = "pat"
telegram_id = {PAT}
models = ["solo"]
"#,
        workspace = workspace.display(),
        state = root.join("state").display(),
    ))
    .unwrap();
    config.validate().unwrap();
    let config = Arc::new(config);

    let directory = Arc::new(Directory::default());
    let store = Arc::new(ScheduleStore::new(&config.workspace));
    let models = Arc::new(Models::load(Arc::clone(&config)));
    let daemon = {
        let daemon = xshell_gateway::daemon(
            &config,
            Arc::clone(&directory),
            Arc::clone(&store),
            Arc::clone(&models),
        )
        .unwrap();
        let arguments = xshell_gateway::daemon_arguments(&config);
        thread::spawn(move || daemon.run_with_args(arguments))
    };
    let (to_gateway, inbound) = tokio::sync::mpsc::unbounded_channel();
    let (sent, replies) = mpsc::channel();
    let chat = Arc::new(FakeChat {
        inbound: tokio::sync::Mutex::new(inbound),
        sent: Mutex::new(sent),
    });
    let gateway = Gateway::new(
        Arc::clone(&config),
        directory,
        store,
        models,
        [chat as Arc<dyn Transport>],
    )
    .unwrap();
    thread::spawn(move || {
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(gateway.run());
    });
    let ask = |sender: i64, text: &str| {
        to_gateway
            .send(Inbound {
                service: Service::Telegram,
                sender: sender.to_string(),
                chat: sender.to_string(),
                text: text.into(),
                attachments: Vec::new(),
            })
            .unwrap();
        let (chat, reply) = replies.recv_timeout(REPLY_TIMEOUT).expect("no reply");
        assert_eq!(chat, sender);
        reply
    };
    let requests_for = |model: &str| -> Vec<Value> {
        requests
            .lock()
            .unwrap()
            .iter()
            .filter(|request| request["model"] == model)
            .cloned()
            .collect()
    };
    let count = || requests.lock().unwrap().len();

    assert_eq!(ask(ALICE, "hello"), "Hi from big.");
    assert_eq!(requests_for("big-1").len(), 1);

    // Commands are answered by the gateway, not a model.
    let reply = ask(ALICE, "!model");
    assert_eq!(
        reply,
        "You're talking with big (big-1). You can switch to small with !model NAME."
    );
    let reply = ask(ALICE, "!model huge");
    assert!(reply.contains("no model called huge"), "{reply}");
    assert!(reply.contains("big, small"), "{reply}");
    // Telegram's slash form, with the bot's name, works too.
    let reply = ask(ALICE, "/model@sybil_bot small");
    assert!(
        reply.starts_with("Switched to small (small-1). The conversation carries on"),
        "{reply}"
    );
    assert!(reply.contains("smaller context window"), "{reply}");
    assert_eq!(count(), 1);
    // The choice is kept for a restart.
    let choices: Value =
        serde_json::from_slice(&std::fs::read(root.join("state/model-choices.json")).unwrap())
            .unwrap();
    assert_eq!(choices, json!({"alice": "small"}));

    // The other model carries on the same conversation.
    assert_eq!(ask(ALICE, "what did I say?"), "You said hello.");
    let small = requests_for("small-1");
    assert_eq!(small.len(), 1);
    let said = conversation(&small[0]);
    assert!(said.iter().any(|text| text.ends_with("hello")), "{said:?}");
    assert!(said.iter().any(|text| text == "Hi from big."), "{said:?}");

    // Big fails before doing anything: its fallback answers, and says so.
    assert!(ask(ALICE, "!model big").starts_with("Switched to big (big-1)."));
    assert_eq!(
        ask(ALICE, "are you there?"),
        "Here, from small.\n\n(answered by small: big was unavailable)"
    );
    // The failed try left nothing behind: small saw the message once.
    let small = requests_for("small-1");
    let said = conversation(&small[1]);
    assert_eq!(
        said.iter()
            .filter(|text| text.ends_with("are you there?"))
            .count(),
        1,
        "{said:?}"
    );

    // The next turn goes back to big. Its session_status call reports
    // which model the conversation is on and what the last turn did.
    assert_eq!(ask(ALICE, "which model are you?"), "I'm big.");
    let big = requests_for("big-1");
    assert_eq!(big.len(), 4);
    let tools: Vec<&str> = big[2]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|tool| tool["function"]["name"].as_str())
        .collect();
    assert!(tools.contains(&"session_status"), "{tools:?}");
    let result = big[3]["messages"]
        .as_array()
        .unwrap()
        .iter()
        .rev()
        .find(|message| message["role"] == "tool")
        .unwrap()["content"]
        .as_str()
        .unwrap()
        .to_owned();
    let status: Value = serde_json::from_str(&result).unwrap();
    assert_eq!(status["current_model"]["name"], "big", "{status}");
    // Alice has no skills configured; the report says so rather than
    // leaving the agent to guess.
    assert_eq!(status["skills"], json!([]), "{status}");
    assert_eq!(status["current_model"]["fallback"], "small", "{status}");
    assert_eq!(status["last_turn"]["answered_by"], "small", "{status}");
    assert_eq!(status["last_turn"]["fell_back_from"], "big", "{status}");
    assert!(
        status["context_used_percent_estimate"].is_number(),
        "{status}"
    );

    // A turn that asked for a tool is not tried on another model: the tool
    // may have done something.
    let before = requests_for("small-1").len();
    assert!(ask(ALICE, "list my notes").contains("something went wrong"));
    assert_eq!(requests_for("small-1").len(), before);

    let status = ask(ALICE, "!status");
    assert!(status.starts_with("Model: big (big-1)\n"), "{status}");
    assert!(status.contains("Also available: small"), "{status}");
    assert!(
        status.contains("If big fails, small answers instead."),
        "{status}"
    );
    assert!(status.contains("Conversation: "), "{status}");
    assert!(
        status.contains("Subagents: small, or solo for those that use tools"),
        "{status}"
    );

    // Big's subagents run on the models big names for them. Solo is not
    // on Alice's list: subagent models come with the model, not the user.
    assert_eq!(
        ask(ALICE, "what have I saved?"),
        "You haven't saved anything yet."
    );
    let reader = requests_for("small-1").pop().unwrap();
    let said = conversation(&reader);
    assert!(
        said.iter().any(|text| text == "List the user's notes."),
        "{said:?}"
    );
    // A read-only subagent gets only the tools that read, and none to
    // delegate with.
    let tools = offered(&reader);
    assert!(tools.contains(&"memory_list".to_owned()), "{tools:?}");
    assert!(!tools.contains(&"memory_write".to_owned()), "{tools:?}");
    assert!(!tools.contains(&"delegate_task".to_owned()), "{tools:?}");
    // The context is the provider's count of big's last request, not the
    // subagent's.
    let status = ask(ALICE, "!status");
    assert!(
        status.contains("the last request was 54,321 tokens, 54% of big's 100,000"),
        "{status}"
    );

    assert_eq!(ask(ALICE, "remember that I like tea"), "Noted.");
    let actor = requests_for("solo-1");
    assert_eq!(actor.len(), 1);
    let tools = offered(&actor[0]);
    assert!(tools.contains(&"memory_write".to_owned()), "{tools:?}");
    assert!(!tools.contains(&"delegate_task".to_owned()), "{tools:?}");
    assert!(offered(&requests_for("big-1").pop().unwrap()).contains(&"delegate_task".to_owned()));

    // Pat has only one model, and can't switch to anyone else's.
    assert_eq!(
        ask(PAT, "!model big"),
        "There's no model called big for you. You can use solo."
    );
    assert_eq!(
        ask(PAT, "!model"),
        "You're talking with solo (solo-1). It's the only model set up for you."
    );
    assert_eq!(count(), 14);

    // SAFETY: kill(2) has no memory-safety preconditions; the daemon in this
    // process handles SIGTERM as a shutdown request.
    let signalled = unsafe { libc::kill(libc::getpid(), libc::SIGTERM) };
    assert_eq!(signalled, 0);
    for _ in 0..400 {
        if daemon.is_finished() {
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }
    assert!(daemon.is_finished(), "the daemon did not shut down");
    daemon.join().unwrap().unwrap();
}
