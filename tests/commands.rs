//! Commands while a turn is running: `!status`, `!model` and `!cancel` are
//! answered at once instead of waiting behind the turn, and `!cancel` stops
//! it. End to end: the gateway, the embedded daemon, and a fake
//! chat-completions endpoint whose first response never comes.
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
const REPLY_TIMEOUT: Duration = Duration::from_secs(30);
/// A response that is never sent.
const HOLD: u16 = 0;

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
    let held = Arc::new(Mutex::new(Vec::new()));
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
            if status == HOLD {
                // A model that is thinking forever: never answer.
                held.lock().unwrap().push(socket);
                continue;
            }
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

#[test]
fn commands_are_answered_while_a_turn_runs_and_cancel_stops_it() {
    let temporary = TempDir::new().unwrap();
    let root = temporary.path().canonicalize().unwrap();
    let workspace = root.join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::write(workspace.join("SOUL.md"), "You are Sybil.\n").unwrap();

    let (base_url, requests) = fake_model(vec![
        // The first turn's model never answers.
        (HOLD, String::new()),
        says("Hello from small."),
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

[models.small]
provider = "openai"
model = "small-1"
base_url = "{base_url}"

[[users]]
name = "alice"
telegram_id = {ALICE}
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
    let say = |text: &str| {
        to_gateway
            .send(Inbound::text(
                Service::Telegram,
                &ALICE.to_string(),
                &ALICE.to_string(),
                text,
            ))
            .unwrap();
    };
    let reply = || replies.recv_timeout(REPLY_TIMEOUT).expect("no reply").1;

    say("hello");
    // Wait until the turn has reached the model, which then holds it.
    for _ in 0..200 {
        if !requests.lock().unwrap().is_empty() {
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(
        requests.lock().unwrap().len(),
        1,
        "the turn reached the model"
    );

    // Each command is answered while the turn still runs.
    say("!status");
    let status = reply();
    assert!(status.starts_with("Model: big"), "{status}");
    assert!(
        status.contains("Working on your message: running for"),
        "{status}"
    );
    say("!model small");
    let switched = reply();
    assert!(
        switched.starts_with("Switched to small (small-1)."),
        "{switched}"
    );
    assert!(
        switched.contains("your next message goes to small"),
        "{switched}"
    );
    say("!model");
    assert!(reply().starts_with("You're talking with small"));

    say("!cancel");
    assert_eq!(reply(), "Stopping what I'm working on.");
    assert_eq!(reply(), "(Stopped.)");

    // The next message goes to the model chosen during the turn.
    say("hi again");
    assert_eq!(reply(), "Hello from small.");
    assert_eq!(requests.lock().unwrap()[1]["model"], "small-1");
    // With nothing running, there is nothing to cancel.
    say("!cancel");
    assert_eq!(reply(), "Nothing is running.");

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
