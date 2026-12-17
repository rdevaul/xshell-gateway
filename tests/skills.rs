//! Skills end to end: the gateway gives each user the skills the
//! configuration names, the embedded daemon pins them, and the agent sees
//! the index and reads a skill with `skill_read`. The skill is a real one
//! signed by skill-signer (`tests/fixtures/skills`).
//!
//! Like `slice.rs`, this file holds one test: the daemon installs its
//! SIGTERM handler in the process, and the test signals it to stop.

use async_trait::async_trait;
use serde_json::{Value, json};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::Path;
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
const HASH: &str = "b721a0d5af184b329d9539327268ac8b54ae3b9188b5e5113aef10f166f13c96";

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

/// A chat-completions endpoint that gives `responses` in order and keeps
/// each request body.
fn fake_model(responses: Vec<String>) -> (String, Arc<Mutex<Vec<Value>>>) {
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
                "HTTP/1.1 200 X\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\n\
Connection: close\r\n\r\n{body}",
                body.len()
            );
            socket.write_all(response.as_bytes()).unwrap();
        }
    });
    (format!("http://{address}"), requests)
}

fn says(content: &str) -> String {
    let chunk = json!({"choices": [{"delta": {"content": content}}]});
    format!("data: {chunk}\n\ndata: [DONE]\n\n")
}

fn calls(name: &str, arguments: Value) -> String {
    let chunk = json!({"choices": [{"delta": {"tool_calls": [{
        "index": 0,
        "id": "call_1",
        "function": {"name": name, "arguments": arguments.to_string()},
    }]}}]});
    format!("data: {chunk}\n\ndata: [DONE]\n\n")
}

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

fn system_prompt(request: &Value) -> String {
    request["messages"][0]["content"]
        .as_str()
        .unwrap_or_default()
        .to_owned()
}

fn last_tool_result(request: &Value) -> String {
    request["messages"]
        .as_array()
        .unwrap()
        .iter()
        .rev()
        .find(|message| message["role"] == "tool")
        .and_then(|message| message["content"].as_str())
        .unwrap_or_default()
        .to_owned()
}

fn fixtures() -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/skills")
}

#[test]
fn a_user_s_agent_has_the_skills_the_configuration_names() {
    let temporary = TempDir::new().unwrap();
    let root = temporary.path().canonicalize().unwrap();
    let workspace = root.join("workspace");
    let state = root.join("state");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::write(workspace.join("SOUL.md"), "You are Sybil.\n").unwrap();

    // The operator trusts the fixture's signer and installs its skill.
    let signers = root.join("skill_signers");
    std::fs::copy(fixtures().join("allowed_signers"), &signers).unwrap();
    let xshell_config = root.join("xshell.toml");
    std::fs::write(
        &xshell_config,
        format!(
            "[session_fabric.skills]\nenabled = true\nallowed_signers = \"{}\"\n",
            signers.display()
        ),
    )
    .unwrap();
    {
        let trusted = xshell_skills::TrustedSigners::load(&signers).unwrap();
        let revoked = xshell_skills::RevokedKeys::default();
        let trust = xshell_skills::Trust {
            signers: &trusted,
            revoked: &revoked,
            now: std::time::SystemTime::now(),
        };
        xshell_skills::SkillStore::open(&state.join("skills"))
            .unwrap()
            .install(&fixtures().join("fixture-skill"), trust, None, false)
            .unwrap();
    }

    let (base_url, requests) = fake_model(vec![
        calls("skill_read", json!({"name": "fixture-skill"})),
        says("I read it."),
        says("Hi Pat."),
    ]);
    // Alice has no shell, so the fixture's script cannot run, and the skill
    // needs no leave to run scripts uncontained. "absent" is not installed.
    let config: Config = toml::from_str(&format!(
        r#"
workspace = "{workspace}"
state_directory = "{state}"
xshell_config = "{xshell_config}"

[model]
provider = "openai"
model = "fake-1"
base_url = "{base_url}"

[[users]]
name = "alice"
telegram_id = {ALICE}
skills = ["fixture-skill", "absent"]

[[users]]
name = "pat"
telegram_id = {PAT}
"#,
        workspace = workspace.display(),
        state = state.display(),
        xshell_config = xshell_config.display(),
    ))
    .unwrap();
    config.validate().unwrap();
    config.check_skills().unwrap();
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
            .send(Inbound::text(
                Service::Telegram,
                &sender.to_string(),
                &sender.to_string(),
                text,
            ))
            .unwrap();
        let (chat, reply) = replies.recv_timeout(REPLY_TIMEOUT).expect("no reply");
        assert_eq!(chat, sender);
        reply
    };

    assert_eq!(ask(ALICE, "use your skill"), "I read it.");
    let first = requests.lock().unwrap()[0].clone();
    let system = system_prompt(&first);
    // The workspace's context comes first, then the skills index.
    let soul = system
        .find("You are Sybil.")
        .expect("the workspace context");
    let index = system.find("## Skills").expect("the skills index");
    assert!(soul < index, "{system}");
    assert!(
        system.contains("- fixture-skill: A fixture signed by skill-signer"),
        "{system}"
    );
    assert!(!system.contains("absent"), "{system}");
    assert!(offered(&first).contains(&"skill_read".to_owned()));
    let read = last_tool_result(&requests.lock().unwrap()[1]);
    assert!(
        read.contains("signed by fixture-signer@example.com"),
        "{read}"
    );
    assert!(read.ends_with("Run `scripts/hello.sh`.\n"), "{read}");

    assert_eq!(ask(PAT, "hello"), "Hi Pat.");
    let pats = requests.lock().unwrap()[2].clone();
    assert!(!offered(&pats).contains(&"skill_read".to_owned()));
    assert!(!system_prompt(&pats).contains("## Skills"));

    // Alice's session is pinned to the version that was current.
    let mut client =
        xshell_session::SessionClient::connect(&config.socket(), "skills-test").unwrap();
    let sessions = client.list().unwrap();
    let alice = sessions
        .iter()
        .find(|session| session.name.contains("alice"))
        .unwrap();
    assert_eq!(alice.skills.len(), 1);
    assert_eq!(alice.skills[0].name, "fixture-skill");
    assert_eq!(alice.skills[0].manifest_sha256, HASH);
    drop(client);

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
