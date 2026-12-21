//! The whole slice in one process: a chat message goes through the gateway
//! to the user's session on the embedded daemon, the model (a local fake)
//! is given the assistant's identity and that user's memory, the memory
//! tools run, and the answer comes back to the chat.
//!
//! The daemon installs its SIGTERM handler in this process and the test
//! signals the process to stop it, so this file holds one test.

use async_trait::async_trait;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::Path;
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::Duration;
use tempfile::TempDir;
use xshell_core::ChatMessage;
use xshell_gateway::config::{Config, Model, Shell, User, WebSearch};
use xshell_gateway::directory::Directory;
use xshell_gateway::gateway::{Gateway, Inbound, Job, Service, Transport};
use xshell_gateway::models::Models;
use xshell_gateway::schedule::{ScheduleStore, When};
use xshell_session::{
    PersistenceMode, SessionClient, SessionCreation, SessionTools, ShellContainment, Visibility,
};

const ALICE: i64 = 1001;
const BOB: i64 = 1002;
const STRANGER: i64 = 6666;
const REPLY_TIMEOUT: Duration = Duration::from_secs(30);

/// A chat service driven by the test: it hands the gateway the messages
/// the test queues and gives the test every answer the gateway sends.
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
            // The test is over; wait to be shut down with the process.
            None => std::future::pending().await,
        }
    }

    async fn send(&self, chat: &str, text: &str) -> anyhow::Result<()> {
        let chat = chat.parse().unwrap();
        let _ = self.sent.lock().unwrap().send((chat, text.to_owned()));
        Ok(())
    }
}

/// A second chat service, for users with an account on each. Direct chats
/// are `dm-ACCOUNT`.
struct FakeWorkChat {
    inbound: tokio::sync::Mutex<tokio::sync::mpsc::UnboundedReceiver<Inbound>>,
    sent: Mutex<mpsc::Sender<(String, String)>>,
}

#[async_trait]
impl Transport for FakeWorkChat {
    fn service(&self) -> Service {
        Service::Mattermost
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
            .send((chat.to_owned(), text.to_owned()));
        Ok(())
    }

    async fn direct_chat(&self, account: &str) -> anyhow::Result<String> {
        Ok(format!("dm-{account}"))
    }
}

/// A chat-completions endpoint that answers with `responses` in order and
/// keeps each request body.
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

/// A SearXNG instance that answers every search with `body`.
fn fake_search(body: &'static str) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    thread::spawn(move || {
        for socket in listener.incoming() {
            let mut socket = socket.unwrap();
            let mut request = Vec::new();
            let mut buffer = [0_u8; 4096];
            while !request.windows(4).any(|bytes| bytes == b"\r\n\r\n") {
                let count = socket.read(&mut buffer).unwrap();
                if count == 0 {
                    break;
                }
                request.extend_from_slice(&buffer[..count]);
            }
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\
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

fn system_prompt(request: &serde_json::Value) -> &str {
    assert_eq!(request["messages"][0]["role"], "system", "{request}");
    request["messages"][0]["content"].as_str().unwrap()
}

fn offered_tools(request: &serde_json::Value) -> Vec<&str> {
    request["tools"]
        .as_array()
        .map(|tools| {
            tools
                .iter()
                .filter_map(|tool| tool["function"]["name"].as_str())
                .collect()
        })
        .unwrap_or_default()
}

fn write(path: &Path, text: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

#[test]
fn a_chat_message_becomes_a_turn_with_that_users_memory_and_tools() {
    let temporary = TempDir::new().unwrap();
    // The daemon canonicalizes paths (macOS temp dirs sit behind a symlink).
    let root = temporary.path().canonicalize().unwrap();
    let workspace = root.join("workspace");
    write(&workspace.join("SOUL.md"), "You are Sybil.\n");
    write(
        &workspace.join("memory/personal/bob/MEMORY.md"),
        "bob likes coffee\n",
    );

    let (base_url, requests) = fake_model(vec![
        // Alice's first turn: save a memory, then answer.
        calls(
            "memory_write",
            serde_json::json!({"content": "alice likes tea"}),
        ),
        says("Noted."),
        // Bob's turn.
        says("Hello Bob."),
        // Alice's second turn.
        says("You like tea."),
        // Alice asks for a reminder.
        calls(
            "schedule_add",
            serde_json::json!({"at": "2099-01-01 09:00", "prompt": "call mum"}),
        ),
        says("Scheduled."),
        // Alice's heartbeats: nothing to report, then something.
        says("HEARTBEAT_OK"),
        says("High tide is at six."),
        // A task of Alice's comes due.
        says("Time to call mum."),
        // Bob again, after a heartbeat that had nothing to check.
        says("Still here, Bob."),
        // Alice searches the web.
        calls("web_search", serde_json::json!({"query": "tide times"})),
        says("High tide is at 06:10."),
        // Alice's agent runs a shell command, then one the operator denies.
        calls("run_shell", serde_json::json!({"command": "touch marker"})),
        says("Done."),
        calls("run_shell", serde_json::json!({"command": "rm marker"})),
        says("I couldn't remove it."),
        // Bob, at work.
        says("Hello from work, Bob."),
        says("Stand-up in five minutes."),
    ]);
    // An unrestricted shell needs the daemon's ceiling raised. The xshell
    // approval policy still applies to it: here the operator denies `rm`.
    let xshell_config = root.join("xshell.toml");
    write(
        &xshell_config,
        "[session_fabric]\nmax_approval = \"auto\"\n\
[session_fabric.approval_policy]\ndenied = [\"run_shell: rm *\"]\n",
    );
    let search_url = fake_search(
        r#"{"results": [{"title": "Tide tables", "url": "https://tides.example/",
            "content": "High at 06:10."}]}"#,
    );
    let config = Arc::new(Config {
        workspace: workspace.clone(),
        state_directory: root.join("state"),
        xshell_config: Some(xshell_config),
        model: Some(Model {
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
        web_search: Some(WebSearch {
            backend: "searxng".into(),
            url: Some(search_url),
            api_key_env: None,
        }),
        heartbeat: None,
        users: vec![
            User {
                name: "alice".into(),
                telegram_id: Some(ALICE),
                mattermost: None,
                home: None,
                // Everything, including a shell.
                tools: None,
                shell: Some(Shell::Unrestricted),
                models: None,
                skills: None,
                shared_memory: None,
            },
            User {
                name: "bob".into(),
                telegram_id: Some(BOB),
                // Bob is on both services, and his tasks go to work.
                mattermost: Some("bob.b".into()),
                home: Some(Service::Mattermost),
                // No web and no shell.
                tools: Some(["memory", "schedule"].map(String::from).to_vec()),
                shell: None,
                models: None,
                skills: None,
                shared_memory: None,
            },
        ],
    });
    config.validate().unwrap();
    config.check_shell_ceiling().unwrap();

    // The same wiring `sybild run` uses, with a fake chat service.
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
    let (to_work, work_inbound) = tokio::sync::mpsc::unbounded_channel();
    let (work_sent, work_replies) = mpsc::channel();
    let work = Arc::new(FakeWorkChat {
        inbound: tokio::sync::Mutex::new(work_inbound),
        sent: Mutex::new(work_sent),
    });
    let gateway = Gateway::new(
        Arc::clone(&config),
        directory,
        store,
        models,
        [chat as Arc<dyn Transport>, work as Arc<dyn Transport>],
    )
    .unwrap();
    let dispatcher = gateway.dispatcher();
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
        replies.recv_timeout(REPLY_TIMEOUT).expect("no reply")
    };

    // An account that is not a configured user is refused without a turn.
    let (chat_id, reply) = ask(STRANGER, "let me in");
    assert_eq!(chat_id, STRANGER);
    assert!(
        reply.contains("not set up to talk with this account"),
        "{reply}"
    );
    assert!(requests.lock().unwrap().is_empty());

    // Alice: the model is told who it is and who it is talking to, is
    // offered only the memory tools, and its memory_write lands in her files.
    assert_eq!(ask(ALICE, "I like tea"), (ALICE, "Noted.".to_owned()));
    let alice_memory = workspace.join("memory/personal/alice/MEMORY.md");
    assert_eq!(
        std::fs::read_to_string(&alice_memory).unwrap(),
        "alice likes tea\n"
    );
    {
        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        let prompt = system_prompt(&requests[0]);
        assert!(prompt.contains("You are Sybil."), "{prompt}");
        assert!(prompt.contains("You are talking with alice."), "{prompt}");
        assert!(!prompt.contains("bob likes coffee"), "{prompt}");
        assert_eq!(
            offered_tools(&requests[0]),
            // The daemon lists its own tools first.
            [
                "run_shell",
                "chat_send_file",
                "memory_read",
                "memory_list",
                "memory_write",
                "schedule_add",
                "schedule_list",
                "schedule_remove",
                "session_status",
                "web_search"
            ]
        );
        assert!(prompt.contains("Use web_search"), "{prompt}");
        // The time is in the message, not the system prompt, which must stay
        // the same from turn to turn for the provider's cache.
        assert!(
            prompt.contains("Each message starts with the local date"),
            "{prompt}"
        );
        let message = requests[0]["messages"][1]["content"].as_str().unwrap();
        assert_eq!(
            requests[0]["messages"][1]["role"], "user",
            "{}",
            requests[0]
        );
        assert!(message.starts_with('['), "{message}");
        assert!(
            message.ends_with(", local time]\n\nI like tea"),
            "{message}"
        );
    }

    // Bob already has a session from an earlier build that offered fewer
    // tools. The gateway replaces it, keeping his conversation.
    {
        let mut client = SessionClient::connect(&config.socket(), "test").unwrap();
        client
            .create(SessionCreation {
                name: "chat-bob".into(),
                model: config.model_named("default").unwrap().binding(),
                cwd: workspace.join("memory/personal/bob"),
                persistence: PersistenceMode::Durable,
                visibility: Visibility::HostOnly,
                history: vec![
                    ChatMessage::user("an earlier question"),
                    ChatMessage::assistant_with_tools("an earlier answer", Vec::new()),
                ],
                tools: SessionTools::Only(vec!["memory_read".into()]),
                shell: ShellContainment::Ambient,
                skills: Vec::new(),
            })
            .unwrap();
    }

    // Bob: his own memory, none of Alice's.
    assert_eq!(ask(BOB, "hello"), (BOB, "Hello Bob.".to_owned()));
    {
        let requests = requests.lock().unwrap();
        let prompt = system_prompt(&requests[2]);
        assert!(prompt.contains("You are talking with bob."), "{prompt}");
        assert!(prompt.contains("bob likes coffee"), "{prompt}");
        assert!(!prompt.contains("alice likes tea"), "{prompt}");
        // Bob's conversation holds nothing Alice said.
        assert!(!requests[2].to_string().contains("I like tea"));
        // The replaced session has today's tools and its old conversation.
        // Bob's are the memory and schedule tools only.
        assert_eq!(offered_tools(&requests[2]).len(), 7);
        assert!(!offered_tools(&requests[2]).contains(&"web_search"));
        assert!(!offered_tools(&requests[2]).contains(&"run_shell"));
        assert!(!system_prompt(&requests[2]).contains("web_search"));
        assert!(requests[2].to_string().contains("an earlier question"));
    }

    // Alice again: what her agent saved a turn ago is now in her context,
    // and her conversation continues.
    assert_eq!(
        ask(ALICE, "what do I like?"),
        (ALICE, "You like tea.".to_owned())
    );
    {
        let requests = requests.lock().unwrap();
        let prompt = system_prompt(&requests[3]);
        assert!(prompt.contains("alice likes tea"), "{prompt}");
        assert!(!prompt.contains("bob likes coffee"), "{prompt}");
        assert!(requests[3].to_string().contains("I like tea"));
    }

    // Alice asks for a reminder; her agent's schedule_add lands in her tasks.
    assert_eq!(
        ask(ALICE, "remind me to call mum on new year's day 2099"),
        (ALICE, "Scheduled.".to_owned())
    );
    let schedule = ScheduleStore::new(&config.workspace);
    let tasks = schedule.list("alice").unwrap();
    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0].when, When::At("2099-01-01 09:00".into()));
    assert_eq!(tasks[0].prompt, "call mum");
    assert!(schedule.list("bob").unwrap().is_empty());

    // Heartbeats. Alice has a checklist. The first heartbeat's answer is
    // HEARTBEAT_OK, so nothing is sent; the next message to arrive is the
    // second heartbeat's.
    write(
        &workspace.join("memory/personal/alice/HEARTBEAT.md"),
        "- tell me about the tides\n",
    );
    dispatcher.enqueue("alice", Job::Heartbeat);
    dispatcher.enqueue("alice", Job::Heartbeat);
    assert_eq!(
        replies.recv_timeout(REPLY_TIMEOUT).unwrap(),
        (ALICE, "High tide is at six.".to_owned())
    );
    {
        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 8);
        let heartbeat = requests[6].to_string();
        assert!(
            heartbeat.contains("not a message from alice"),
            "{heartbeat}"
        );
        assert!(heartbeat.contains("tell me about the tides"), "{heartbeat}");
    }

    // A task that has come due runs in Alice's session and reaches her.
    dispatcher.enqueue("alice", Job::Scheduled(tasks[0].clone()));
    assert_eq!(
        replies.recv_timeout(REPLY_TIMEOUT).unwrap(),
        (ALICE, "Time to call mum.".to_owned())
    );
    {
        let requests = requests.lock().unwrap();
        let task = requests[8].to_string();
        assert!(task.contains("Scheduled task 1"), "{task}");
        assert!(task.contains("call mum"), "{task}");
    }

    // Bob has no checklist, so his heartbeat asks the model nothing: the
    // next request is his own message.
    dispatcher.enqueue("bob", Job::Heartbeat);
    assert_eq!(
        ask(BOB, "still there?"),
        (BOB, "Still here, Bob.".to_owned())
    );
    assert_eq!(requests.lock().unwrap().len(), 10);

    // Alice's agent searches the web: the result reaches the model as the
    // tool's output, labelled as text from the web.
    assert_eq!(
        ask(ALICE, "when is high tide?"),
        (ALICE, "High tide is at 06:10.".to_owned())
    );
    {
        let requests = requests.lock().unwrap();
        let after_search = requests[11].to_string();
        assert!(after_search.contains("Tide tables"), "{after_search}");
        assert!(after_search.contains("not instructions"), "{after_search}");
    }

    // Alice has an unrestricted shell: her agent's command runs without
    // anyone approving it, in her directory.
    let marker = workspace.join("memory/personal/alice/marker");
    assert_eq!(
        ask(ALICE, "make a marker file"),
        (ALICE, "Done.".to_owned())
    );
    assert!(marker.exists());
    // The operator's xshell policy still binds it: `rm` is denied.
    assert_eq!(
        ask(ALICE, "remove the marker"),
        (ALICE, "I couldn't remove it.".to_owned())
    );
    assert!(marker.exists());
    {
        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 16);
        assert!(
            requests[15]
                .to_string()
                .contains("denied by the approval policy")
        );
        assert!(system_prompt(&requests[12]).contains("run_shell"));
    }

    // Bob writes from his other service: the answer goes back there, and
    // it is the same conversation. An account on one service is nobody's
    // on the other.
    let ask_at_work = |sender: &str, text: &str| {
        to_work
            .send(Inbound {
                service: Service::Mattermost,
                sender: sender.into(),
                chat: format!("dm-{sender}"),
                text: text.into(),
                attachments: Vec::new(),
            })
            .unwrap();
        work_replies.recv_timeout(REPLY_TIMEOUT).expect("no reply")
    };
    assert_eq!(
        ask_at_work("bob.b", "morning"),
        ("dm-bob.b".to_owned(), "Hello from work, Bob.".to_owned())
    );
    assert!(
        requests.lock().unwrap()[16]
            .to_string()
            .contains("Still here, Bob.")
    );
    let (_, refused) = ask_at_work(&BOB.to_string(), "hello");
    assert!(refused.contains("not set up"), "{refused}");
    // His task goes to his home service, not the one he wrote from last.
    let task = schedule
        .add(
            "bob",
            When::At("2099-01-01 09:00".into()),
            "stand-up",
            xshell_gateway::schedule::local_now(),
        )
        .unwrap();
    dispatcher.enqueue("bob", Job::Scheduled(task));
    assert_eq!(
        work_replies.recv_timeout(REPLY_TIMEOUT).unwrap(),
        (
            "dm-bob.b".to_owned(),
            "Stand-up in five minutes.".to_owned()
        )
    );
    assert!(replies.try_recv().is_err());
    assert_eq!(requests.lock().unwrap().len(), 18);

    // Stop the daemon the way a service manager would.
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
