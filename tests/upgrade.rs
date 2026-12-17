//! Upgrading: this build takes over a workspace and state directory written
//! by an older one, and each user's conversation carries on.
//!
//! The fixtures in `tests/fixtures/state/` were written by
//! `tests/write_state_fixture.rs` at older commits, with
//! `scripts/make-state-fixture.sh`. Each holds two users' sessions: alice,
//! with a shell, who saved a memory and scheduled a task, and bob, with the
//! memory tools only, who said hello.

use async_trait::async_trait;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::Path;
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::Duration;
use tempfile::TempDir;
use xshell_gateway::config::{Config, Model, Shell, User};
use xshell_gateway::directory::Directory;
use xshell_gateway::gateway::{Gateway, Inbound, Service, Transport};
use xshell_gateway::models::Models;
use xshell_gateway::schedule::{ScheduleStore, When};
use xshell_session::SessionClient;

/// The fixture this test upgrades from. One per process: the daemon takes
/// over the process's SIGTERM handling, so a second fixture gets a test file
/// of its own that calls [`upgrade_from`].
const FIXTURE: &str = "v0.1-xshell-e07d8c5";

const ALICE: i64 = 1001;
const BOB: i64 = 1002;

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
        let chat = chat.parse().unwrap();
        let _ = self.sent.lock().unwrap().send((chat, text.to_owned()));
        Ok(())
    }
}

fn fake_model(responses: Vec<String>) -> (String, Arc<Mutex<Vec<serde_json::Value>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let requests = Arc::new(Mutex::new(Vec::new()));
    let recorded = Arc::clone(&requests);
    thread::spawn(move || {
        for body in responses {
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
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\n\
Connection: close\r\n\r\n{body}",
                body.len()
            );
            socket.write_all(response.as_bytes()).unwrap();
        }
    });
    (format!("http://{address}"), requests)
}

fn says(content: &str) -> String {
    let chunk = serde_json::json!({"choices": [{"delta": {"content": content}}]});
    format!("data: {chunk}\n\ndata: [DONE]\n\n")
}

/// Copy a fixture tree into `to`, putting `root` back for `@ROOT@`.
fn restore(from: &Path, to: &Path, root: &str) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap().flatten() {
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            restore(&entry.path(), &target, root);
        } else {
            let bytes = std::fs::read(entry.path()).unwrap();
            let bytes = match String::from_utf8(bytes) {
                Ok(text) => text.replace("@ROOT@", root).into_bytes(),
                Err(error) => error.into_bytes(),
            };
            std::fs::write(target, bytes).unwrap();
        }
    }
}

#[test]
fn conversations_carry_on_from_an_older_build() {
    upgrade_from(FIXTURE);
}

fn upgrade_from(fixture: &str) {
    let source = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/state")
        .join(fixture);
    let temporary = TempDir::new().unwrap();
    let root = temporary.path().canonicalize().unwrap();
    restore(&source, &root, &root.display().to_string());
    std::fs::remove_file(root.join("VERSION")).ok();
    let xshell_config = root.join("xshell.toml");
    std::fs::write(
        &xshell_config,
        "[session_fabric]\nmax_approval = \"auto\"\n",
    )
    .unwrap();

    let (base_url, requests) = fake_model(vec![says("You like tea."), says("Hi again, Bob.")]);
    let config = Arc::new(Config {
        workspace: root.join("workspace"),
        state_directory: root.join("state"),
        xshell_config: Some(xshell_config),
        model: Some(Model {
            // The fixture's sessions were bound to another fake model's
            // address, so the gateway updates their binding too.
            profile_name: Some("fake".into()),
            provider: "openai".into(),
            model: "fake-model".into(),
            base_url,
            api_key_env: None,
            max_history_bytes: None,
            context_tokens: None,
            reserve_output_tokens: None,
            anthropic: Default::default(),
            fallback: None,
            vision: false,
            max_images: None,
            subagent_model: None,
            tool_model: None,
        }),
        models: Default::default(),
        default_models: None,
        telegram: None,
        mattermost: None,
        web_search: None,
        heartbeat: None,
        users: vec![
            User {
                name: "alice".into(),
                telegram_id: Some(ALICE),
                mattermost: None,
                home: None,
                tools: None,
                shell: Some(Shell::Unrestricted),
                models: None,
                skills: None,
                shared_memory: None,
            },
            User {
                name: "bob".into(),
                telegram_id: Some(BOB),
                mattermost: None,
                home: None,
                tools: Some(vec!["memory".into()]),
                shell: None,
                models: None,
                skills: None,
                shared_memory: None,
            },
        ],
    });
    config.validate().unwrap();

    let directory = Arc::new(Directory::default());
    let store = Arc::new(ScheduleStore::new(&config.workspace));
    let models = Arc::new(Models::load(Arc::clone(&config)));
    {
        let daemon = xshell_gateway::daemon(
            &config,
            Arc::clone(&directory),
            Arc::clone(&store),
            Arc::clone(&models),
        )
        .unwrap();
        let arguments = xshell_gateway::daemon_arguments(&config);
        thread::spawn(move || daemon.run_with_args(arguments));
    }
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
        replies
            .recv_timeout(Duration::from_secs(30))
            .expect("no reply")
            .1
    };

    // Alice's conversation and memory are where the older build left them.
    assert_eq!(ask(ALICE, "what do I like?"), "You like tea.");
    // Bob's too, and his session holds nothing of alice's.
    assert_eq!(ask(BOB, "hello again"), "Hi again, Bob.");
    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    let alice = requests[0].to_string();
    assert!(alice.contains("You are talking with alice."), "{alice}");
    assert!(alice.contains("alice likes tea"), "{alice}");
    assert!(
        alice.contains("I like tea"),
        "the old conversation is gone: {alice}"
    );
    assert!(alice.contains("Noted."), "{alice}");
    assert!(alice.contains("run_shell"), "{alice}");
    let bob = requests[1].to_string();
    assert!(
        bob.contains("Hello Bob."),
        "the old conversation is gone: {bob}"
    );
    assert!(!bob.contains("tea"), "{bob}");
    assert!(!bob.contains("run_shell"), "{bob}");

    // Alice's task survived.
    let tasks = ScheduleStore::new(&config.workspace).list("alice").unwrap();
    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0].when, When::At("2099-01-01 09:00".into()));

    // The older sessions were taken over, not duplicated.
    let mut client = SessionClient::connect(&config.socket(), "upgrade-test").unwrap();
    let mut names: Vec<String> = client
        .list()
        .unwrap()
        .into_iter()
        .map(|session| session.name)
        .collect();
    names.sort();
    assert_eq!(names, ["chat-alice", "chat-bob"]);
}
