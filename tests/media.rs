//! `chat_send_file` end to end: the agent sends a file from the user's
//! outbox into the chat, which gets it as what it is (here an image), and a
//! file outside the user's memory is refused.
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
use xshell_gateway::media::{Kind, OutgoingFile};
use xshell_gateway::models::Models;
use xshell_gateway::schedule::ScheduleStore;

const ALICE: i64 = 1001;
const REPLY_TIMEOUT: Duration = Duration::from_secs(30);
/// A response that is never sent.
const HOLD: u16 = 0;

struct FakeChat {
    inbound: tokio::sync::Mutex<tokio::sync::mpsc::UnboundedReceiver<Inbound>>,
    sent: Mutex<mpsc::Sender<(i64, String)>>,
    files: Mutex<Vec<(String, OutgoingFile)>>,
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

    async fn send_file(&self, chat: &str, file: &OutgoingFile) -> anyhow::Result<()> {
        self.files
            .lock()
            .unwrap()
            .push((chat.to_owned(), file.clone()));
        Ok(())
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

fn calls(name: &str, arguments: Value) -> (u16, String) {
    let chunk = json!({"choices": [{"delta": {"tool_calls": [{
        "index": 0,
        "id": "call_1",
        "function": {"name": name, "arguments": arguments.to_string()},
    }]}}]});
    (200, format!("data: {chunk}\n\ndata: [DONE]\n\n"))
}

fn says(content: &str) -> (u16, String) {
    let chunk = json!({"choices": [{"delta": {"content": content}}]});
    (200, format!("data: {chunk}\n\ndata: [DONE]\n\n"))
}

#[test]
fn the_agent_sends_a_file_from_the_outbox_and_nothing_from_elsewhere() {
    let temporary = TempDir::new().unwrap();
    let root = temporary.path().canonicalize().unwrap();
    let workspace = root.join("workspace");
    std::fs::create_dir_all(workspace.join("memory/personal/alice/outbox")).unwrap();
    std::fs::create_dir_all(workspace.join("memory/personal/bob")).unwrap();
    std::fs::write(workspace.join("SOUL.md"), "You are Sybil.\n").unwrap();
    let red = std::fs::read(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/red.png"),
    )
    .unwrap();
    std::fs::write(
        workspace.join("memory/personal/alice/outbox/render.png"),
        &red,
    )
    .unwrap();
    std::fs::write(
        workspace.join("memory/personal/bob/MEMORY.md"),
        "bob's notes",
    )
    .unwrap();

    let (base_url, requests) = fake_model(vec![
        calls(
            "chat_send_file",
            json!({"path": "outbox/render.png", "caption": "The render"}),
        ),
        calls("chat_send_file", json!({"path": "../bob/MEMORY.md"})),
        says("Sent."),
    ]);
    let config: Config = toml::from_str(&format!(
        r#"
workspace = "{workspace}"
state_directory = "{state}"

[model]
provider = "openai"
model = "m-1"
base_url = "{base_url}"

[[users]]
name = "alice"
telegram_id = {ALICE}

[[users]]
name = "bob"
telegram_id = 1002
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
        files: Mutex::new(Vec::new()),
    });
    let gateway = Gateway::new(
        Arc::clone(&config),
        directory,
        store,
        models,
        [Arc::clone(&chat) as Arc<dyn Transport>],
    )
    .unwrap();
    thread::spawn(move || {
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(gateway.run());
    });

    to_gateway
        .send(Inbound::text(
            Service::Telegram,
            &ALICE.to_string(),
            &ALICE.to_string(),
            "show me the render",
        ))
        .unwrap();
    let (to, reply) = replies.recv_timeout(REPLY_TIMEOUT).expect("no reply");
    assert_eq!((to, reply.as_str()), (ALICE, "Sent."));

    // The render went to Alice's chat, as an image, with its caption.
    let files = chat.files.lock().unwrap().clone();
    assert_eq!(files.len(), 1, "only the outbox file was sent");
    let (to, file) = &files[0];
    assert_eq!(to, &ALICE.to_string());
    assert_eq!(file.name, "render.png");
    assert_eq!(file.kind, Kind::Image);
    assert_eq!(file.mime, "image/png");
    assert_eq!(file.bytes, red);
    assert_eq!(file.caption.as_deref(), Some("The render"));

    // The tool told the model what happened each time.
    let results: Vec<String> = requests
        .lock()
        .unwrap()
        .iter()
        .skip(1)
        .map(|request| {
            request["messages"]
                .as_array()
                .unwrap()
                .iter()
                .rev()
                .find(|message| message["role"] == "tool")
                .and_then(|message| message["content"].as_str())
                .unwrap_or_default()
                .to_owned()
        })
        .collect();
    assert!(results[0].contains("sent render.png (image"), "{results:?}");
    assert!(
        results[1].contains("only files in your own memory"),
        "{results:?}"
    );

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
