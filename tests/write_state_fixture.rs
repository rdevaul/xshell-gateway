//! Writes a state fixture for `tests/upgrade.rs`: a workspace and daemon
//! state directory left by this build after a short conversation. Ignored by
//! `cargo test`; `scripts/make-state-fixture.sh` runs it at an older commit.
//!
//! It uses only what every version of the gateway has had (the
//! configuration file format, `Gateway`, `daemon`), so this file can be
//! copied into an older checkout and still compile.
//!
//! Absolute paths in the output are replaced with `@ROOT@`, which the
//! upgrade test puts back. The sessions' user and host name are replaced
//! with fixed ones (the daemon sets its own when it loads them), so the
//! fixture says nothing about the machine that wrote it. The socket, its
//! control token and the lock file are left out.

use async_trait::async_trait;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::Path;
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::Duration;
use xshell_gateway::config::Config;
use xshell_gateway::directory::Directory;
use xshell_gateway::gateway::{Gateway, Inbound, Service, Transport};
use xshell_gateway::models::Models;
use xshell_gateway::schedule::ScheduleStore;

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

fn fake_model(responses: Vec<String>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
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
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\n\
Connection: close\r\n\r\n{body}",
                body.len()
            );
            socket.write_all(response.as_bytes()).unwrap();
        }
    });
    format!("http://{address}")
}

fn says(content: &str) -> String {
    let chunk = serde_json::json!({"choices": [{"delta": {"content": content}}]});
    format!("data: {chunk}\n\ndata: [DONE]\n\n")
}

fn calls(name: &str, arguments: serde_json::Value) -> String {
    let chunk = serde_json::json!({"choices": [{"delta": {"tool_calls": [{
        "index": 0,
        "id": "call_1",
        "function": {"name": name, "arguments": arguments.to_string()},
    }]}}]});
    format!("data: {chunk}\n\ndata: [DONE]\n\n")
}

/// Copy `from` into `to`, with `root` replaced by `@ROOT@` in every file
/// that is text. Sockets and other special files are skipped.
fn copy_tree(from: &Path, to: &Path, root: &str) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap().flatten() {
        let kind = entry.file_type().unwrap();
        let target = to.join(entry.file_name());
        let name = entry.file_name().to_string_lossy().into_owned();
        if kind.is_dir() {
            copy_tree(&entry.path(), &target, root);
        } else if kind.is_file() && !name.ends_with(".token") && !name.ends_with(".lock") {
            let bytes = std::fs::read(entry.path()).unwrap();
            let bytes = match String::from_utf8(bytes) {
                Ok(text) => text.replace(root, "@ROOT@").into_bytes(),
                Err(error) => error.into_bytes(),
            };
            std::fs::write(target, bytes).unwrap();
        }
    }
}

#[test]
#[ignore = "writes a fixture; run with scripts/make-state-fixture.sh"]
fn write_a_state_fixture() {
    let output = std::path::PathBuf::from(
        std::env::var_os("SYBIL_FIXTURE_OUT").expect("SYBIL_FIXTURE_OUT is not set"),
    );
    assert!(
        !output.exists(),
        "{} already exists; remove it first",
        output.display()
    );
    let temporary = tempfile::TempDir::new().unwrap();
    let root = temporary.path().canonicalize().unwrap();
    let workspace = root.join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::write(workspace.join("SOUL.md"), "You are Sybil.\n").unwrap();

    let base_url = fake_model(vec![
        calls(
            "memory_write",
            serde_json::json!({"content": "alice likes tea"}),
        ),
        says("Noted."),
        says("Hello Bob."),
        calls(
            "schedule_add",
            serde_json::json!({"at": "2099-01-01 09:00", "prompt": "call mum"}),
        ),
        says("Scheduled."),
    ]);
    std::fs::write(
        root.join("xshell.toml"),
        "[session_fabric]\nmax_approval = \"auto\"\n",
    )
    .unwrap();
    let source = format!(
        r#"
workspace = "{workspace}"
state_directory = "{state}"
xshell_config = "{xshell}"

[model]
profile_name = "fake"
provider = "openai"
model = "fake-model"
base_url = "{base_url}"

[[users]]
name = "alice"
telegram_id = {ALICE}
shell = "unrestricted"

[[users]]
name = "bob"
telegram_id = {BOB}
tools = ["memory"]
"#,
        workspace = workspace.display(),
        state = root.join("state").display(),
        xshell = root.join("xshell.toml").display(),
    );
    let config: Config = toml::from_str(&source).unwrap();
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
        replies
            .recv_timeout(Duration::from_secs(30))
            .expect("no reply")
            .1
    };
    assert_eq!(ask(ALICE, "I like tea"), "Noted.");
    assert_eq!(ask(BOB, "hello"), "Hello Bob.");
    assert_eq!(ask(ALICE, "remind me to call mum in 2099"), "Scheduled.");

    // Stop the daemon so that everything it keeps is on disk.
    // SAFETY: kill(2) has no memory-safety preconditions; the daemon in this
    // process handles SIGTERM as a shutdown request.
    assert_eq!(unsafe { libc::kill(libc::getpid(), libc::SIGTERM) }, 0);
    for _ in 0..400 {
        if daemon.is_finished() {
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }
    assert!(daemon.is_finished(), "the daemon did not shut down");
    daemon.join().unwrap().unwrap();

    let root_text = root.display().to_string();
    copy_tree(&workspace, &output.join("workspace"), &root_text);
    copy_tree(&root.join("state"), &output.join("state"), &root_text);
    let sessions = output.join("state/sessions.json");
    let mut state: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&sessions).unwrap()).unwrap();
    for session in state["sessions"].as_array_mut().unwrap() {
        session["descriptor"]["user"] = "fixture-user".into();
        session["descriptor"]["host_alias"] = "fixture-host".into();
    }
    std::fs::write(
        &sessions,
        serde_json::to_string_pretty(&state).unwrap() + "\n",
    )
    .unwrap();
}
