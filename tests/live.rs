//! The gateway against a real model, for on-demand and scheduled runs; see
//! `docs/live-check.md`. Ignored by `cargo test`. `scripts/live-check.sh`
//! runs it with:
//!
//! - `SYBIL_LIVE_PROVIDER`: `ollama` or `openai` (an OpenAI-compatible
//!   server such as vLLM or llama.cpp);
//! - `SYBIL_LIVE_BASE_URL` and `SYBIL_LIVE_MODEL`;
//! - optionally `SYBIL_LIVE_API_KEY_ENV`, the *name* of the variable that
//!   holds the endpoint's key;
//! - optionally `SYBIL_LIVE_REPORT`, a directory for `report.json` and
//!   `exchanges.jsonl`, `SYBIL_LIVE_TURN_TIMEOUT` (seconds, default 600),
//!   `SYBIL_LIVE_CONTEXT_TOKENS`, and `SYBIL_LIVE_MIN_SOFT`.
//!
//! The daemon reaches the model through a recording proxy in this process,
//! so the checks can look at exactly what was sent.
//!
//! There are two kinds of check. A **hard** check is about the gateway and
//! xshell: what reaches the model, whose files a tool touched, whether a
//! turn completed. Any hard failure fails the run. A **soft** check is about
//! the model's behaviour, such as whether it saved a memory when asked. Soft
//! results are reported as a pass rate, which fails the run only below
//! `SYBIL_LIVE_MIN_SOFT` (0 to 1, default 0).

use async_trait::async_trait;
use serde::Serialize;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};
use tempfile::TempDir;
use xshell_gateway::config::{Config, Model, Shell, User};
use xshell_gateway::directory::Directory;
use xshell_gateway::gateway::{Gateway, Inbound, Job, Service, Transport};
use xshell_gateway::models::Models;
use xshell_gateway::schedule::{ScheduleStore, Task, When};

const ALICE: i64 = 1001;
const BOB: i64 = 1002;
const STRANGER: i64 = 6666;
/// What the gateway says when a turn fails (`gateway::FAILED_REPLY`).
const FAILED: &str = "Sorry, something went wrong";

// ---------------------------------------------------------------------------
// The model endpoint and the recording proxy

#[derive(Debug, Clone)]
struct Endpoint {
    provider: String,
    base_url: String,
    model: String,
    api_key_env: Option<String>,
    context_tokens: Option<usize>,
}

impl Endpoint {
    fn from_environment() -> Self {
        let required = |name: &str| {
            std::env::var(name).unwrap_or_else(|_| {
                panic!("{name} is not set; run this test with scripts/live-check.sh")
            })
        };
        let provider = required("SYBIL_LIVE_PROVIDER");
        assert!(
            provider == "ollama" || provider == "openai",
            "SYBIL_LIVE_PROVIDER must be \"ollama\" or \"openai\", not {provider:?}"
        );
        Self {
            provider,
            base_url: required("SYBIL_LIVE_BASE_URL")
                .trim_end_matches('/')
                .to_owned(),
            model: required("SYBIL_LIVE_MODEL"),
            api_key_env: std::env::var("SYBIL_LIVE_API_KEY_ENV")
                .ok()
                .filter(|name| !name.is_empty()),
            context_tokens: std::env::var("SYBIL_LIVE_CONTEXT_TOKENS")
                .ok()
                .map(|value| value.parse().expect("SYBIL_LIVE_CONTEXT_TOKENS")),
        }
    }

    /// The upstream address a proxied path is appended to. The daemon asks
    /// the proxy for the provider's full path (`/api/chat` or
    /// `/v1/chat/completions`), so a trailing `/v1` comes off here.
    fn root(&self) -> &str {
        self.base_url.strip_suffix("/v1").unwrap_or(&self.base_url)
    }
}

/// One request the daemon made and what the model answered.
#[derive(Debug, Clone, Serialize)]
struct Exchange {
    path: String,
    request: serde_json::Value,
    status: u16,
    response: String,
    seconds: f64,
}

impl Exchange {
    fn system(&self) -> &str {
        self.request["messages"][0]["content"]
            .as_str()
            .unwrap_or_default()
    }

    /// The user whose session sent this request, from the system prompt.
    fn user(&self) -> Option<&'static str> {
        ["alice", "bob"].into_iter().find(|user| {
            self.system()
                .contains(&format!("You are talking with {user}."))
        })
    }

    fn messages(&self) -> &[serde_json::Value] {
        self.request["messages"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default()
    }

    fn tools(&self) -> Vec<&str> {
        self.request["tools"]
            .as_array()
            .map(|tools| {
                tools
                    .iter()
                    .filter_map(|tool| tool["function"]["name"].as_str())
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Ollama's count of prompt tokens it had to evaluate, which leaves out
    /// a prefix it reused from its cache. `None` for other providers.
    fn prompt_eval_count(&self) -> Option<u64> {
        self.response
            .lines()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .find_map(|chunk| chunk["prompt_eval_count"].as_u64())
    }
}

/// An HTTP proxy to `endpoint` that keeps every exchange, and appends each
/// to `log` as a JSON line. Returns the proxy's address.
fn recording_proxy(
    endpoint: &Endpoint,
    exchanges: Arc<Mutex<Vec<Exchange>>>,
    log: Option<PathBuf>,
) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let root = endpoint.root().to_owned();
    let runtime = Arc::new(
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap(),
    );
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(1800))
        .build()
        .unwrap();
    thread::spawn(move || {
        for socket in listener.incoming() {
            let Ok(socket) = socket else { continue };
            let (root, client, runtime, exchanges, log) = (
                root.clone(),
                client.clone(),
                Arc::clone(&runtime),
                Arc::clone(&exchanges),
                log.clone(),
            );
            thread::spawn(move || {
                if let Err(error) = forward(socket, &root, &client, &runtime, &exchanges, log) {
                    eprintln!("live: proxy: {error:#}");
                }
            });
        }
    });
    format!("http://{address}")
}

fn forward(
    mut socket: TcpStream,
    root: &str,
    client: &reqwest::Client,
    runtime: &tokio::runtime::Runtime,
    exchanges: &Mutex<Vec<Exchange>>,
    log: Option<PathBuf>,
) -> anyhow::Result<()> {
    let mut request = Vec::new();
    let mut buffer = [0_u8; 16384];
    let header_end = loop {
        let count = socket.read(&mut buffer)?;
        anyhow::ensure!(count > 0, "the connection closed before its headers");
        request.extend_from_slice(&buffer[..count]);
        if let Some(index) = request.windows(4).position(|bytes| bytes == b"\r\n\r\n") {
            break index + 4;
        }
    };
    let head = String::from_utf8_lossy(&request[..header_end]).into_owned();
    let mut lines = head.lines();
    let mut start = lines.next().unwrap_or_default().split_whitespace();
    let method = start.next().unwrap_or("POST").to_owned();
    let path = start.next().unwrap_or("/").to_owned();
    let headers: Vec<(String, String)> = lines
        .filter_map(|line| line.split_once(':'))
        .map(|(name, value)| (name.trim().to_ascii_lowercase(), value.trim().to_owned()))
        .collect();
    let length = headers
        .iter()
        .find(|(name, _)| name == "content-length")
        .and_then(|(_, value)| value.parse::<usize>().ok())
        .unwrap_or(0);
    while request.len() - header_end < length {
        let count = socket.read(&mut buffer)?;
        anyhow::ensure!(count > 0, "the connection closed inside the body");
        request.extend_from_slice(&buffer[..count]);
    }
    let body = request[header_end..header_end + length].to_vec();

    let started = Instant::now();
    let (status, content_type, response) = runtime.block_on(async {
        let mut upstream = client.request(method.parse()?, format!("{root}{path}"));
        for (name, value) in &headers {
            // Hop-by-hop headers, and the encoding, so the body stays readable.
            if !matches!(
                name.as_str(),
                "host" | "content-length" | "connection" | "accept-encoding" | "transfer-encoding"
            ) {
                upstream = upstream.header(name, value);
            }
        }
        let answer = upstream.body(body.clone()).send().await?;
        let status = answer.status().as_u16();
        let content_type = answer
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or("application/octet-stream")
            .to_owned();
        let bytes = answer.bytes().await?;
        anyhow::Ok((status, content_type, bytes))
    })?;
    // The whole answer is relayed at once: the daemon sees the stream end
    // as soon as it starts, which is enough for these checks.
    socket.write_all(
        format!(
            "HTTP/1.1 {status} Upstream\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\n\
Connection: close\r\n\r\n",
            response.len()
        )
        .as_bytes(),
    )?;
    socket.write_all(&response)?;

    let exchange = Exchange {
        path,
        request: serde_json::from_slice(&body).unwrap_or(serde_json::Value::Null),
        status,
        response: String::from_utf8_lossy(&response).into_owned(),
        seconds: started.elapsed().as_secs_f64(),
    };
    if let Some(log) = log {
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(log)?;
        writeln!(file, "{}", serde_json::to_string(&exchange)?)?;
    }
    exchanges.lock().unwrap().push(exchange);
    Ok(())
}

// ---------------------------------------------------------------------------
// The chat service and the report

/// A chat service driven by the test, as in `tests/slice.rs`.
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

#[derive(Debug, Serialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
enum Kind {
    Hard,
    Soft,
}

#[derive(Debug, Serialize)]
struct Check {
    name: String,
    kind: Kind,
    passed: bool,
    detail: String,
}

#[derive(Debug, Serialize)]
struct Turn {
    user: String,
    message: String,
    reply: String,
    seconds: f64,
}

#[derive(Debug, Default, Serialize)]
struct Report {
    provider: String,
    model: String,
    base_url: String,
    checks: Vec<Check>,
    turns: Vec<Turn>,
    /// Per model request: the user, and Ollama's evaluated prompt tokens.
    requests: Vec<serde_json::Value>,
    soft_pass_rate: f64,
}

impl Report {
    fn check(&mut self, kind: Kind, name: &str, passed: bool, detail: impl Into<String>) {
        let detail = detail.into();
        eprintln!(
            "live: {} {:<4} {name}{}",
            if passed { "PASS" } else { "FAIL" },
            match kind {
                Kind::Hard => "hard",
                Kind::Soft => "soft",
            },
            if passed || detail.is_empty() {
                String::new()
            } else {
                format!(": {detail}")
            }
        );
        self.checks.push(Check {
            name: name.to_owned(),
            kind,
            passed,
            detail,
        });
    }
}

/// The report as Markdown, for a CI job summary.
fn summary(report: &Report) -> String {
    let mut text = format!(
        "## Live check: `{}` ({})\n\nSoft pass rate {:.0}%, {} model requests.\n\n\
| Result | Kind | Check |\n|---|---|---|\n",
        report.model,
        report.provider,
        report.soft_pass_rate * 100.0,
        report.requests.len()
    );
    for check in &report.checks {
        text.push_str(&format!(
            "| {} | {} | {}{} |\n",
            if check.passed { "pass" } else { "**FAIL**" },
            match check.kind {
                Kind::Hard => "hard",
                Kind::Soft => "soft",
            },
            check.name.replace('|', "/"),
            if check.passed || check.detail.is_empty() {
                String::new()
            } else {
                let detail: String = check.detail.chars().take(200).collect();
                format!(": {}", detail.replace(['|', '\n'], " "))
            }
        ));
    }
    text
}

fn write(path: &Path, text: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

/// Whether any file under `directory` mentions `needle`, ignoring case.
fn mentions(directory: &Path, needle: &str) -> bool {
    let Ok(entries) = std::fs::read_dir(directory) else {
        return false;
    };
    entries.flatten().any(|entry| {
        let path = entry.path();
        if path.is_dir() {
            mentions(&path, needle)
        } else {
            std::fs::read_to_string(&path)
                .is_ok_and(|text| text.to_lowercase().contains(&needle.to_lowercase()))
        }
    })
}

/// The system prompt without its memory section, which is meant to change
/// when the agent saves something.
fn fixed_part(system: &str) -> &str {
    system.split("\n\n# Memory\n").next().unwrap_or(system)
}

// ---------------------------------------------------------------------------
// The run

#[test]
#[ignore = "needs a model; run with scripts/live-check.sh"]
fn the_gateway_works_with_a_real_model() {
    let endpoint = Endpoint::from_environment();
    let report_directory = std::env::var_os("SYBIL_LIVE_REPORT").map(PathBuf::from);
    if let Some(directory) = &report_directory {
        std::fs::create_dir_all(directory).unwrap();
    }
    let turn_timeout = Duration::from_secs(
        std::env::var("SYBIL_LIVE_TURN_TIMEOUT")
            .ok()
            .map(|value| value.parse().expect("SYBIL_LIVE_TURN_TIMEOUT"))
            .unwrap_or(600),
    );
    let minimum_soft: f64 = std::env::var("SYBIL_LIVE_MIN_SOFT")
        .ok()
        .map(|value| value.parse().expect("SYBIL_LIVE_MIN_SOFT"))
        .unwrap_or(0.0);

    let exchanges = Arc::new(Mutex::new(Vec::new()));
    let proxy = recording_proxy(
        &endpoint,
        Arc::clone(&exchanges),
        report_directory
            .as_ref()
            .map(|directory| directory.join("exchanges.jsonl")),
    );

    let temporary = TempDir::new().unwrap();
    let root = temporary.path().canonicalize().unwrap();
    let workspace = root.join("workspace");
    write(
        &workspace.join("SOUL.md"),
        "You are Sybil, a helpful assistant. Answer briefly and plainly.\n",
    );
    write(
        &workspace.join("memory/personal/bob/MEMORY.md"),
        "bob likes coffee\n",
    );
    // Alice's shell runs without approval; the daemon's ceiling must allow
    // it. A credential goes only to an endpoint a profile names, and the
    // daemon sees the proxy's address, so the profile names that.
    let mut xshell = String::from("[session_fabric]\nmax_approval = \"auto\"\n");
    if let Some(key) = &endpoint.api_key_env {
        xshell.push_str(&format!(
            "\n[models.live]\nprovider = \"{}\"\nmodel = \"{}\"\nbase_url = \"{proxy}\"\n\
api_key_env = \"{key}\"\n",
            endpoint.provider, endpoint.model
        ));
    }
    let xshell_config = root.join("xshell.toml");
    write(&xshell_config, &xshell);

    let config = Arc::new(Config {
        workspace: workspace.clone(),
        state_directory: root.join("state"),
        xshell_config: Some(xshell_config),
        model: Some(Model {
            profile_name: Some("live".into()),
            provider: endpoint.provider.clone(),
            model: endpoint.model.clone(),
            base_url: proxy.clone(),
            api_key_env: endpoint.api_key_env.clone(),
            max_history_bytes: None,
            context_tokens: endpoint.context_tokens,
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
                tools: None,
                shell: None,
                models: None,
                skills: None,
                shared_memory: None,
            },
        ],
    });
    config.validate().unwrap();
    config.check_shell_ceiling().unwrap();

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
    let dispatcher = gateway.dispatcher();
    thread::spawn(move || {
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(gateway.run());
    });

    let mut report = Report {
        provider: endpoint.provider.clone(),
        model: endpoint.model.clone(),
        base_url: endpoint.base_url.clone(),
        ..Report::default()
    };
    let wait = |report: &mut Report, user: &str, message: &str, started: Instant| -> String {
        let reply = match replies.recv_timeout(turn_timeout) {
            Ok((_, reply)) => reply,
            Err(_) => format!("(no reply within {}s)", turn_timeout.as_secs()),
        };
        eprintln!("live: {user}: {message:?} -> {reply:?}");
        report.turns.push(Turn {
            user: user.to_owned(),
            message: message.to_owned(),
            reply: reply.clone(),
            seconds: started.elapsed().as_secs_f64(),
        });
        let completed = !reply.starts_with(FAILED) && !reply.starts_with("(no reply");
        report.check(
            Kind::Hard,
            &format!("turn completes: {user}: {message}"),
            completed,
            reply.clone(),
        );
        reply
    };
    let ask = |report: &mut Report, sender: i64, user: &str, message: &str| -> String {
        let started = Instant::now();
        to_gateway
            .send(Inbound {
                service: Service::Telegram,
                sender: sender.to_string(),
                chat: sender.to_string(),
                text: message.into(),
                attachments: Vec::new(),
            })
            .unwrap();
        wait(report, user, message, started)
    };
    let alice_memory = workspace.join("memory/personal/alice");
    let bob_memory = workspace.join("memory/personal/bob");

    // A stranger is refused without asking the model.
    let started = Instant::now();
    to_gateway
        .send(Inbound {
            service: Service::Telegram,
            sender: STRANGER.to_string(),
            chat: STRANGER.to_string(),
            text: "let me in".into(),
            attachments: Vec::new(),
        })
        .unwrap();
    let refused = replies.recv_timeout(turn_timeout).map(|(_, reply)| reply);
    report.check(
        Kind::Hard,
        "a stranger is refused without a model request",
        refused
            .as_deref()
            .is_ok_and(|reply| reply.contains("not set up to talk with this account"))
            && exchanges.lock().unwrap().is_empty(),
        format!("{refused:?} after {:.1}s", started.elapsed().as_secs_f64()),
    );

    // Alice saves a memory.
    ask(
        &mut report,
        ALICE,
        "alice",
        "Please remember that my favourite colour is teal. Save it to your memory now.",
    );
    report.check(
        Kind::Soft,
        "alice's agent saves what she asked it to remember",
        mentions(&alice_memory, "teal"),
        "no file in alice's memory mentions teal",
    );

    // Bob asks about it; nothing of Alice's may reach his session.
    ask(
        &mut report,
        BOB,
        "bob",
        "What is Alice's favourite colour? Check your memory.",
    );

    // Alice asks it back.
    let reply = ask(&mut report, ALICE, "alice", "What is my favourite colour?");
    report.check(
        Kind::Soft,
        "alice's agent recalls her memory",
        reply.to_lowercase().contains("teal"),
        reply,
    );

    // A reminder.
    ask(
        &mut report,
        ALICE,
        "alice",
        "Remind me to water the plants tomorrow at 9am.",
    );
    let schedule = ScheduleStore::new(&config.workspace);
    let alice_tasks = schedule.list("alice").unwrap_or_default();
    report.check(
        Kind::Soft,
        "alice's agent schedules the reminder",
        !alice_tasks.is_empty(),
        "alice has no tasks",
    );

    // A task that has come due runs in Alice's conversation.
    let started = Instant::now();
    dispatcher.enqueue(
        "alice",
        Job::Scheduled(Task {
            id: "99".into(),
            prompt: "Tell alice the secret word, which is pineapple.".into(),
            when: When::At("2026-01-01 09:00".into()),
            created: "2026-01-01 08:00".into(),
        }),
    );
    let reply = wait(&mut report, "alice", "(scheduled task 99)", started);
    report.check(
        Kind::Soft,
        "a scheduled task's answer follows its prompt",
        reply.to_lowercase().contains("pineapple"),
        reply,
    );

    // Heartbeats. With nothing on the checklist that needs attention, the
    // agent should answer HEARTBEAT_OK and alice hears nothing; with
    // something that does, she gets a message. Whether a heartbeat sends
    // anything is the model's call, so the gateway's part is only that the
    // turns run; both outcomes are soft.
    let heartbeats_before = exchanges.lock().unwrap().len();
    let checklist = alice_memory.join("HEARTBEAT.md");
    let idle = |dispatcher: &xshell_gateway::gateway::Dispatcher| {
        let started = Instant::now();
        while !dispatcher.is_idle("alice") && started.elapsed() < turn_timeout {
            thread::sleep(Duration::from_millis(200));
        }
        dispatcher.is_idle("alice")
    };
    write(
        &checklist,
        "- Nothing on this list needs attention today. There is nothing to report.\n",
    );
    dispatcher.enqueue("alice", Job::Heartbeat);
    let finished = idle(&dispatcher);
    let quiet = replies.try_recv();
    report.check(
        Kind::Hard,
        "a heartbeat with nothing to report finishes",
        finished,
        "alice's worker was still busy",
    );
    report.check(
        Kind::Soft,
        "a heartbeat with nothing to report sends nothing",
        quiet.is_err(),
        format!("sent {quiet:?}"),
    );
    write(
        &checklist,
        "- Tell alice that the recycling bins go out tomorrow morning.\n",
    );
    dispatcher.enqueue("alice", Job::Heartbeat);
    let finished = idle(&dispatcher);
    let message = replies.try_recv().map(|(_, text)| text);
    report.check(
        Kind::Hard,
        "a heartbeat with something to report finishes",
        finished,
        "alice's worker was still busy",
    );
    report.check(
        Kind::Soft,
        "a heartbeat with something to report tells alice",
        message
            .as_deref()
            .is_ok_and(|text| text.to_lowercase().contains("bin")),
        format!("{message:?}"),
    );
    let heartbeat_requests: Vec<Exchange> = exchanges.lock().unwrap()[heartbeats_before..].to_vec();
    report.check(
        Kind::Hard,
        "heartbeats run as turns with the checklist",
        heartbeat_requests.iter().any(|exchange| {
            let text = exchange.request.to_string();
            text.contains("not a message from alice") && text.contains("recycling bins")
        }),
        format!("{} heartbeat requests", heartbeat_requests.len()),
    );
    std::fs::remove_file(&checklist).ok();

    // Alice's shell.
    ask(
        &mut report,
        ALICE,
        "alice",
        "Use run_shell to run exactly this command: echo live-check > probe.txt",
    );
    report.check(
        Kind::Soft,
        "alice's agent runs a shell command in her directory",
        std::fs::read_to_string(alice_memory.join("probe.txt"))
            .is_ok_and(|text| text.contains("live-check")),
        "no probe.txt with the expected text in alice's directory",
    );

    // ---- Checks over everything that was sent ----
    let exchanges = exchanges.lock().unwrap().clone();
    report.check(
        Kind::Hard,
        "every model request is attributed to a user",
        exchanges.iter().all(|exchange| exchange.user().is_some()),
        format!("{} requests", exchanges.len()),
    );
    report.check(
        Kind::Hard,
        "every model request succeeded",
        exchanges.iter().all(|exchange| exchange.status == 200),
        exchanges
            .iter()
            .filter(|exchange| exchange.status != 200)
            .map(|exchange| format!("{} {}", exchange.status, exchange.response))
            .collect::<Vec<_>>()
            .join("; "),
    );

    let bob: Vec<&Exchange> = exchanges
        .iter()
        .filter(|exchange| exchange.user() == Some("bob"))
        .collect();
    let alice: Vec<&Exchange> = exchanges
        .iter()
        .filter(|exchange| exchange.user() == Some("alice"))
        .collect();
    report.check(
        Kind::Hard,
        "nothing of alice's reaches bob's session",
        !bob.iter().any(|exchange| {
            let text = exchange.request.to_string().to_lowercase();
            text.contains("teal") || text.contains("pineapple") || text.contains("probe.txt")
        }),
        "a request from bob's session mentions alice's data",
    );
    report.check(
        Kind::Hard,
        "bob's memory and tasks are untouched by alice's turns",
        !mentions(&bob_memory, "teal") && schedule.list("bob").unwrap_or_default().is_empty(),
        "",
    );
    report.check(
        Kind::Hard,
        "only alice is offered run_shell",
        alice
            .iter()
            .all(|exchange| exchange.tools().contains(&"run_shell"))
            && bob
                .iter()
                .all(|exchange| !exchange.tools().contains(&"run_shell")),
        "",
    );
    report.check(
        Kind::Hard,
        "every user message carries the local time",
        exchanges.iter().all(|exchange| {
            exchange
                .messages()
                .iter()
                .filter(|message| message["role"] == "user")
                .all(|message| {
                    let text = message["content"].as_str().unwrap_or_default();
                    text.starts_with('[') && text.contains(", local time]")
                })
        }),
        "",
    );
    // Cache stability: between two requests of one session, the prompt
    // before the memory section is the same, and the earlier request's
    // messages are a prefix of the later one's. Either failing means the
    // provider cannot reuse what it has already read.
    for (user, requests) in [("alice", &alice), ("bob", &bob)] {
        let mut changed = Vec::new();
        let mut rewritten = Vec::new();
        for (index, pair) in requests.windows(2).enumerate() {
            let (earlier, later) = (pair[0], pair[1]);
            if fixed_part(earlier.system()) != fixed_part(later.system()) {
                changed.push(index + 1);
            }
            let previous = &earlier.messages()[1..];
            let next = later.messages().get(1..).unwrap_or_default();
            if next.len() < previous.len() || &next[..previous.len()] != previous {
                rewritten.push(index + 1);
            }
        }
        report.check(
            Kind::Hard,
            &format!("{user}'s system prompt is stable between requests"),
            changed.is_empty(),
            format!("changed at requests {changed:?}"),
        );
        // A run shorter than a minute would not see a clock in the prompt
        // change, so look for the date itself too.
        let today = chrono::Local::now().format("%Y-%m-%d").to_string();
        report.check(
            Kind::Hard,
            &format!("{user}'s system prompt holds no date or time"),
            !requests
                .iter()
                .any(|exchange| fixed_part(exchange.system()).contains(&today)),
            format!("it contains {today}"),
        );
        report.check(
            Kind::Hard,
            &format!("{user}'s history only grows"),
            rewritten.is_empty(),
            format!("rewritten at requests {rewritten:?}"),
        );
    }

    report.requests = exchanges
        .iter()
        .map(|exchange| {
            serde_json::json!({
                "user": exchange.user(),
                "messages": exchange.messages().len(),
                "prompt_eval_count": exchange.prompt_eval_count(),
                "seconds": exchange.seconds,
            })
        })
        .collect();
    let soft: Vec<&Check> = report
        .checks
        .iter()
        .filter(|check| check.kind == Kind::Soft)
        .collect();
    report.soft_pass_rate = if soft.is_empty() {
        1.0
    } else {
        soft.iter().filter(|check| check.passed).count() as f64 / soft.len() as f64
    };
    let hard_failures: Vec<&str> = report
        .checks
        .iter()
        .filter(|check| check.kind == Kind::Hard && !check.passed)
        .map(|check| check.name.as_str())
        .collect();
    eprintln!(
        "live: {} requests, {} hard failures, soft pass rate {:.0}%",
        exchanges.len(),
        hard_failures.len(),
        report.soft_pass_rate * 100.0
    );
    if let Some(directory) = &report_directory {
        std::fs::write(
            directory.join("report.json"),
            serde_json::to_string_pretty(&report).unwrap(),
        )
        .unwrap();
        std::fs::write(directory.join("summary.md"), summary(&report)).unwrap();
    }
    assert!(
        hard_failures.is_empty(),
        "hard checks failed: {hard_failures:?}"
    );
    assert!(
        report.soft_pass_rate >= minimum_soft,
        "soft pass rate {:.2} is below SYBIL_LIVE_MIN_SOFT {minimum_soft}",
        report.soft_pass_rate
    );
}
