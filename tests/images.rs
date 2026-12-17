//! Images sent in chat, end to end: the gateway fetches them from the
//! transport, stores them in the user's session, and passes them to a model
//! that takes images; a model that doesn't is told they were sent, and so
//! is the user.
//!
//! Like `slice.rs`, this file holds one test: the daemon installs its
//! SIGTERM handler in the process, and the test signals it to stop.

use async_trait::async_trait;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::Duration;
use tempfile::TempDir;
use xshell_gateway::config::Config;
use xshell_gateway::directory::Directory;
use xshell_gateway::gateway::{Attachment, Gateway, Inbound, Service, Transport};
use xshell_gateway::models::Models;
use xshell_gateway::schedule::ScheduleStore;

const ALICE: i64 = 1001;
const REPLY_TIMEOUT: Duration = Duration::from_secs(30);
/// A 2x2 red PNG.
const RED: &[u8] = include_bytes!("fixtures/red.png");

struct FakeChat {
    inbound: tokio::sync::Mutex<tokio::sync::mpsc::UnboundedReceiver<Inbound>>,
    sent: Mutex<mpsc::Sender<(i64, String)>>,
    /// The files the service holds, by id.
    files: HashMap<String, Vec<u8>>,
    fetched: AtomicUsize,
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

    async fn fetch(&self, attachment: &Attachment, limit: u64) -> anyhow::Result<Vec<u8>> {
        self.fetched.fetch_add(1, Ordering::SeqCst);
        let bytes = self
            .files
            .get(&attachment.id)
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("no such file"))?;
        anyhow::ensure!(bytes.len() as u64 <= limit, "too large");
        Ok(bytes)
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
    let chunk = json!({"choices": [{"delta": {"content": content}}]});
    format!("data: {chunk}\n\ndata: [DONE]\n\n")
}

/// The last user message in `request`: its text, and how many images it
/// carries.
fn last_message(request: &Value) -> (String, usize) {
    let message = request["messages"]
        .as_array()
        .unwrap()
        .iter()
        .rev()
        .find(|message| message["role"] == "user")
        .unwrap();
    match &message["content"] {
        Value::String(text) => (text.clone(), 0),
        Value::Array(parts) => (
            parts
                .iter()
                .filter_map(|part| part["text"].as_str())
                .collect::<Vec<_>>()
                .join("\n"),
            parts
                .iter()
                .filter(|part| part["type"] == "image_url")
                .count(),
        ),
        other => panic!("unexpected content {other}"),
    }
}

fn file(id: &str, name: &str, mime: Option<&str>) -> Attachment {
    Attachment {
        id: id.into(),
        name: name.into(),
        mime: mime.map(str::to_owned),
        size: None,
    }
}

#[test]
fn images_reach_a_model_that_takes_them_and_one_that_doesnt_says_so() {
    let temporary = TempDir::new().unwrap();
    let root = temporary.path().canonicalize().unwrap();
    let workspace = root.join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::write(workspace.join("SOUL.md"), "You are Sybil.\n").unwrap();

    let (base_url, requests) = fake_model(vec![
        says("It's red."),
        says("A picture of nothing."),
        says("I can't see it, sorry."),
    ]);
    let config: Config = toml::from_str(&format!(
        r#"
workspace = "{workspace}"
state_directory = "{state}"
default_models = ["eyes", "plain"]

[models.eyes]
provider = "openai"
model = "eyes-1"
base_url = "{base_url}"
vision = true

[models.plain]
provider = "openai"
model = "plain-1"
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
        files: HashMap::from([
            ("red".to_owned(), RED.to_vec()),
            ("junk".to_owned(), b"not an image at all".to_vec()),
        ]),
        fetched: AtomicUsize::new(0),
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
    let ask = |text: &str, attachments: Vec<Attachment>| {
        let mut message = Inbound::text(
            Service::Telegram,
            &ALICE.to_string(),
            &ALICE.to_string(),
            text,
        );
        message.attachments = attachments;
        to_gateway.send(message).unwrap();
        let (_, reply) = replies.recv_timeout(REPLY_TIMEOUT).expect("no reply");
        reply
    };
    let request = |index: usize| requests.lock().unwrap()[index].clone();

    // An image goes to a model that takes images. A file that isn't one
    // is not passed on, and the user is told; so is one that turns out
    // not to be an image.
    let reply = ask(
        "what colour is this?",
        vec![
            file("red", "red.png", Some("image/png")),
            file("doc", "notes.pdf", Some("application/pdf")),
            file("junk", "mystery", None),
        ],
    );
    assert_eq!(
        reply,
        "It's red.\n\n(notes.pdf was not passed on: only images are, for now.)\n\
(I couldn't open mystery as an image.)"
    );
    let (text, images) = last_message(&request(0));
    assert_eq!(images, 1, "{}", request(0));
    assert!(text.contains("what colour is this?"), "{text}");
    // The PDF was never downloaded.
    assert_eq!(chat.fetched.load(Ordering::SeqCst), 2);

    // An image alone, with no text, is a message too.
    assert_eq!(
        ask("", vec![file("red", "red.png", Some("image/png"))]),
        "A picture of nothing."
    );
    let (text, images) = last_message(&request(1));
    assert_eq!(images, 1);
    assert!(text.contains("only what is attached"), "{text}");

    // A model that doesn't take images is told one was sent, and isn't
    // sent it; the user is told which model can see it. Nothing is
    // downloaded for it.
    assert!(ask("!model plain", Vec::new()).starts_with("Switched to plain"));
    let reply = ask("and this?", vec![file("red", "red.png", Some("image/png"))]);
    assert_eq!(
        reply,
        "I can't see it, sorry.\n\n(plain can't see images. eyes can: switch with !model eyes.)"
    );
    assert_eq!(chat.fetched.load(Ordering::SeqCst), 3);
    let plain = request(2);
    assert_eq!(plain["model"], "plain-1");
    let (text, images) = last_message(&plain);
    assert_eq!(images, 0);
    assert!(
        text.contains("[alice attached red.png, which you can't see"),
        "{text}"
    );
    // The images earlier in the conversation are placeholders for it.
    assert!(!plain.to_string().contains("image_url"), "{plain}");
    assert!(
        plain.to_string().contains("not configured for images"),
        "{plain}"
    );
    assert_eq!(requests.lock().unwrap().len(), 3);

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
