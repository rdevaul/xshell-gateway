//! Routes chat messages to each user's session on the daemon and sends the
//! agent's answer back.
//!
//! Every user has one durable session, limited to the memory tools. A user's
//! messages are handled one at a time by that user's own worker thread, with
//! its own connection to the daemon: a daemon connection controls one
//! session, and the client is blocking. Different users' turns run at the
//! same time, up to the daemon's own limit.

use crate::config::{Config, Shell};
use crate::directory::{Directory, session_name};
use crate::schedule::{ScheduleStore, Task};
use crate::workspace::Workspace;
use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, mpsc};
use std::thread;
use std::time::{Duration, Instant};
use xshell_core::ChatMessage;
use xshell_execution::{
    ApprovalDecision, ApprovalPolicy, ApprovalSource, Approver, ExecutionEvent, TurnLimits,
};
use xshell_session::{
    PersistenceMode, SessionClient, SessionCreation, SessionEventKind, SessionTools,
    ShellContainment, TurnInput, Visibility,
};

/// How long a worker waits for the embedded daemon to accept connections.
const DAEMON_READY_TIMEOUT: Duration = Duration::from_secs(30);
/// How often a typing indicator is renewed while a turn runs; the services
/// show one for about five seconds.
const TYPING_EVERY: Duration = Duration::from_secs(4);
/// How long one events request waits for something to happen.
const EVENT_WAIT_MS: u64 = 1000;
/// What a user is told when their turn fails. Details go to the log: a
/// failure message can quote paths, endpoints, or provider errors.
const FAILED_REPLY: &str = "Sorry, something went wrong and I couldn't answer that.";
const REFUSED_REPLY: &str = "Sorry, I'm not set up to talk with this account.";

/// A chat service the gateway can run on. One process can run on several,
/// each with its own [`Transport`]; a user can have an account on each.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Service {
    Telegram,
    Mattermost,
}

impl Service {
    pub const ALL: [Service; 2] = [Service::Telegram, Service::Mattermost];
}

impl std::fmt::Display for Service {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Service::Telegram => "Telegram",
            Service::Mattermost => "Mattermost",
        })
    }
}

/// A message a person sent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Inbound {
    /// The service it came from, which the answer goes back through.
    pub service: Service,
    /// The sender's account on that service, as the configuration names
    /// it (see [`crate::config::User::account`]).
    pub sender: String,
    /// Where on that service the answer goes.
    pub chat: String,
    pub text: String,
}

/// A chat service the gateway receives messages from and answers on.
#[async_trait]
pub trait Transport: Send + Sync + 'static {
    fn service(&self) -> Service;
    /// Wait for the next messages. An empty list means none arrived yet.
    async fn receive(&self) -> Result<Vec<Inbound>>;
    async fn send(&self, chat: &str, text: &str) -> Result<()>;
    /// The chat that reaches `account` directly, for messages that answer
    /// nothing: heartbeats and scheduled tasks. On Telegram, a private
    /// chat's id is the account's.
    async fn direct_chat(&self, account: &str) -> Result<String> {
        Ok(account.to_owned())
    }
    /// Show that an answer is being written in `chat`, for a few seconds.
    async fn typing(&self, _chat: &str) -> Result<()> {
        Ok(())
    }
}

/// The transports a gateway runs on, by service.
type Transports = Arc<BTreeMap<Service, Arc<dyn Transport>>>;

/// Work for one user's agent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Job {
    /// A message the user sent.
    Chat(Inbound),
    /// A periodic check-in (see [`crate::heartbeat`]).
    Heartbeat,
    /// A scheduled task that has come due (see [`crate::schedule`]).
    Scheduled(Task),
}

pub struct Gateway {
    dispatcher: Arc<Dispatcher>,
    store: Arc<ScheduleStore>,
}

impl Gateway {
    /// `store` must be the one the daemon's schedule tools write to. Each
    /// transport is for a different service.
    pub fn new(
        config: Arc<Config>,
        directory: Arc<Directory>,
        store: Arc<ScheduleStore>,
        transports: impl IntoIterator<Item = Arc<dyn Transport>>,
    ) -> Result<Self> {
        let mut by_service = BTreeMap::new();
        for transport in transports {
            let service = transport.service();
            if by_service.insert(service, transport).is_some() {
                bail!("two transports for {service}");
            }
        }
        Ok(Self {
            dispatcher: Arc::new(Dispatcher {
                config,
                directory,
                transports: Arc::new(by_service),
                runtime: OnceLock::new(),
                workers: Mutex::new(HashMap::new()),
            }),
            store,
        })
    }

    /// Where jobs are handed to users' workers; tests use it to run a
    /// heartbeat or a task without waiting for the clock.
    pub fn dispatcher(&self) -> Arc<Dispatcher> {
        Arc::clone(&self.dispatcher)
    }

    /// Run heartbeats and scheduled tasks on the clock, and receive and
    /// route messages from every transport, until the process ends.
    pub async fn run(self) {
        // Workers answer on this runtime, whichever thread queues their job.
        let _ = self
            .dispatcher
            .runtime
            .set(tokio::runtime::Handle::current());
        tokio::spawn(crate::scheduler::run(
            Arc::clone(&self.dispatcher),
            Arc::clone(&self.store),
        ));
        let receivers: Vec<_> = self
            .dispatcher
            .transports
            .values()
            .map(|transport| {
                tokio::spawn(receive(Arc::clone(&self.dispatcher), Arc::clone(transport)))
            })
            .collect();
        for receiver in receivers {
            // A receiver only ends if it panicked; the others carry on.
            if let Err(error) = receiver.await {
                eprintln!("gateway: a transport stopped: {error}");
            }
        }
        std::future::pending::<()>().await;
    }
}

/// Receive and route `transport`'s messages until the process ends. A
/// failed receive is logged and retried after a pause.
async fn receive(dispatcher: Arc<Dispatcher>, transport: Arc<dyn Transport>) {
    loop {
        match transport.receive().await {
            Ok(messages) => {
                for message in messages {
                    dispatcher.route(&*transport, message).await;
                }
            }
            Err(error) => {
                eprintln!(
                    "gateway: cannot receive {} messages: {error:#}",
                    transport.service()
                );
                tokio::time::sleep(Duration::from_secs(5)).await;
            }
        }
    }
}

/// Hands jobs to each user's worker, starting workers as needed.
pub struct Dispatcher {
    config: Arc<Config>,
    directory: Arc<Directory>,
    transports: Transports,
    /// The gateway's async runtime, set when it starts running.
    runtime: OnceLock<tokio::runtime::Handle>,
    workers: Mutex<HashMap<String, WorkerHandle>>,
}

struct WorkerHandle {
    jobs: mpsc::Sender<Job>,
    /// Jobs queued or running, so the scheduler can tell a busy user.
    pending: Arc<AtomicUsize>,
}

impl Dispatcher {
    pub fn config(&self) -> &Config {
        &self.config
    }

    /// Queue `message` for the user whose account sent it, or refuse it.
    async fn route(&self, transport: &dyn Transport, message: Inbound) {
        let Some(user) = self.config.user_for(message.service, &message.sender) else {
            eprintln!(
                "gateway: refused a message from unknown {} account {}",
                message.service, message.sender
            );
            if let Err(error) = transport.send(&message.chat, REFUSED_REPLY).await {
                eprintln!(
                    "gateway: cannot answer {} account {}: {error:#}",
                    message.service, message.sender
                );
            }
            return;
        };
        self.enqueue(&user.name, Job::Chat(message));
    }

    /// Queue `job` for `user`. Jobs for one user run in the order queued.
    pub fn enqueue(&self, user: &str, job: Job) {
        let Some(runtime) = self.runtime.get().cloned() else {
            eprintln!("gateway: dropped a job for {user}: the gateway is not running yet");
            return;
        };
        let mut workers = self
            .workers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let handle = workers.entry(user.to_owned()).or_insert_with(|| {
            let (jobs, queue) = mpsc::channel();
            let pending = Arc::new(AtomicUsize::new(0));
            let worker = Worker {
                user: user.to_owned(),
                config: Arc::clone(&self.config),
                directory: Arc::clone(&self.directory),
                transports: Arc::clone(&self.transports),
                runtime: runtime.clone(),
                pending: Arc::clone(&pending),
                session: None,
            };
            thread::Builder::new()
                .name(format!("chat-{user}"))
                .spawn(move || worker.run(queue))
                .expect("cannot start a user's worker thread");
            WorkerHandle { jobs, pending }
        });
        handle.pending.fetch_add(1, Ordering::AcqRel);
        if handle.jobs.send(job).is_err() {
            eprintln!("gateway: {user}'s worker stopped; restarting it on the next job");
            workers.remove(user);
        }
    }

    /// Whether `user` has nothing queued or running.
    pub fn is_idle(&self, user: &str) -> bool {
        self.workers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(user)
            .is_none_or(|handle| handle.pending.load(Ordering::Acquire) == 0)
    }
}

/// One user's connection to the daemon and their session on it.
struct Worker {
    user: String,
    config: Arc<Config>,
    directory: Arc<Directory>,
    transports: Transports,
    runtime: tokio::runtime::Handle,
    pending: Arc<AtomicUsize>,
    session: Option<Session>,
}

struct Session {
    client: SessionClient,
    id: String,
    /// The last event sequence this worker has read.
    after: u64,
}

/// Where an answer goes.
enum Destination {
    /// The chat a message came from.
    Chat(Service, String),
    /// A user's own direct chat with the assistant, for this account.
    Home(Service, String),
}

/// How a turn ended, when the daemon could be reached.
enum Outcome {
    Answer(String),
    /// The turn failed or was cancelled; the reason is in the log.
    Failed,
}

impl Worker {
    fn run(mut self, jobs: mpsc::Receiver<Job>) {
        for job in jobs {
            if let Some((to, text)) = self.handle(job)
                && let Err(error) = self.runtime.block_on(self.send(to, &text))
            {
                eprintln!("gateway: cannot send to {}: {error:#}", self.user);
            }
            self.pending.fetch_sub(1, Ordering::AcqRel);
        }
    }

    async fn send(&self, to: Destination, text: &str) -> Result<()> {
        let (service, chat) = match to {
            Destination::Chat(service, chat) => (service, chat),
            Destination::Home(service, account) => {
                let transport = self.transport(service)?;
                (service, transport.direct_chat(&account).await?)
            }
        };
        self.transport(service)?.send(&chat, text).await
    }

    fn transport(&self, service: Service) -> Result<&Arc<dyn Transport>> {
        self.transports
            .get(&service)
            .with_context(|| format!("{service} is not configured"))
    }

    /// Run `job` and return what to send, and where, if anything.
    fn handle(&mut self, job: Job) -> Option<(Destination, String)> {
        // Heartbeats and tasks have no incoming chat to answer; they go to
        // the user's own direct chat on their home service.
        let home = || {
            let home = self.config.user(&self.user).and_then(|user| user.home());
            if home.is_none() {
                eprintln!(
                    "gateway: {} has no chat account to send a heartbeat or task to",
                    self.user
                );
            }
            home.map(|(service, account)| Destination::Home(service, account))
        };
        match job {
            Job::Chat(message) => {
                let typing = self.typing(message.service, &message.chat);
                let outcome = self.turn(&message.text);
                if let Some(typing) = typing {
                    typing.abort();
                }
                let reply = match outcome {
                    Outcome::Answer(answer) => answer,
                    Outcome::Failed => FAILED_REPLY.to_owned(),
                };
                Some((Destination::Chat(message.service, message.chat), reply))
            }
            Job::Heartbeat => {
                let chat = home()?;
                let workspace = Workspace::new(self.config.workspace.clone());
                let prompt = match crate::heartbeat::prompt(&workspace, &self.user) {
                    Ok(prompt) => prompt?,
                    Err(error) => {
                        eprintln!("gateway: {}'s heartbeat: {error:#}", self.user);
                        return None;
                    }
                };
                // A failed heartbeat is not worth a message; it is logged.
                match self.turn(&prompt) {
                    Outcome::Answer(answer) => {
                        crate::heartbeat::visible(&answer).map(|text| (chat, text))
                    }
                    Outcome::Failed => None,
                }
            }
            Job::Scheduled(task) => {
                let chat = home()?;
                let prompt = format!(
                    "[Scheduled task {}, which you set up for {} on {}. This is not a new \
message from them; your answer will be sent to them.]\n\n{}",
                    task.id, self.user, task.created, task.prompt
                );
                let reply = match self.turn(&prompt) {
                    Outcome::Answer(answer) => answer,
                    Outcome::Failed => format!(
                        "Sorry, your scheduled task {} couldn't run: {}",
                        task.id, task.prompt
                    ),
                };
                Some((chat, reply))
            }
        }
    }

    /// Keep a typing indicator up in `chat` until the task is aborted.
    fn typing(&self, service: Service, chat: &str) -> Option<tokio::task::JoinHandle<()>> {
        let transport = Arc::clone(self.transports.get(&service)?);
        let chat = chat.to_owned();
        Some(self.runtime.spawn(async move {
            loop {
                // Only a nicety: a failure is not worth a log line each time.
                let _ = transport.typing(&chat).await;
                tokio::time::sleep(TYPING_EVERY).await;
            }
        }))
    }

    /// Run one turn for `text`. A failure to reach the daemon is logged and
    /// reported as a failed turn, and the connection is reopened next time.
    fn turn(&mut self, text: &str) -> Outcome {
        match self.try_turn(text) {
            Ok(outcome) => outcome,
            Err(error) => {
                eprintln!("gateway: {}'s turn failed: {error:#}", self.user);
                self.session = None;
                Outcome::Failed
            }
        }
    }

    fn try_turn(&mut self, text: &str) -> Result<Outcome> {
        if self.session.is_none() {
            self.session = Some(self.open_session()?);
        }
        let session = self.session.as_mut().expect("the session was just opened");
        let (approval, limits) = match self.config.shell(&self.user) {
            // An unrestricted shell runs commands without asking, and gets
            // the long limits that builds and test suites need.
            Some(Shell::Unrestricted) => (ApprovalPolicy::Auto, Some(TurnLimits::relaxed())),
            // Other sessions hold only tools that need no approval. `ask`
            // is still the right mode: anything that would prompt is denied
            // below, since nobody is at a terminal to answer.
            None => (ApprovalPolicy::Ask, None),
        };
        let turn_id = session.client.submit_with_limits(
            session.id.clone(),
            TurnInput::Agent {
                message: stamped(text, crate::schedule::local_now()),
                images: Vec::new(),
            },
            approval,
            limits,
            None,
        )?;
        let mut answer = None;
        loop {
            let batch = session
                .client
                .events(session.id.clone(), session.after, EVENT_WAIT_MS)?;
            for record in batch.events {
                session.after = record.sequence;
                if record.turn_id != turn_id {
                    continue;
                }
                match record.event {
                    SessionEventKind::Execution { event } => match event {
                        ExecutionEvent::AgentResponse {
                            content,
                            tool_call_count: 0,
                            partial: false,
                            ..
                        } => answer = Some(content),
                        ExecutionEvent::ApprovalRequested { call, .. } => {
                            session.client.approve(
                                session.id.clone(),
                                turn_id.clone(),
                                call.id,
                                ApprovalDecision::Deny,
                                ApprovalSource::new(Approver::NoApprover),
                            )?;
                        }
                        _ => {}
                    },
                    SessionEventKind::TurnCompleted => {
                        return Ok(match answer.filter(|answer| !answer.trim().is_empty()) {
                            Some(answer) => Outcome::Answer(answer),
                            None => {
                                eprintln!(
                                    "gateway: {}'s turn {turn_id} ended with no answer",
                                    self.user
                                );
                                Outcome::Failed
                            }
                        });
                    }
                    SessionEventKind::TurnFailed { message, .. } => {
                        eprintln!("gateway: {}'s turn {turn_id} failed: {message}", self.user);
                        return Ok(Outcome::Failed);
                    }
                    SessionEventKind::TurnCancelled => {
                        eprintln!("gateway: {}'s turn {turn_id} was cancelled", self.user);
                        return Ok(Outcome::Failed);
                    }
                    _ => {}
                }
            }
        }
    }

    /// Connect to the daemon and attach this user's session, creating it the
    /// first time and bringing an older one up to date.
    fn open_session(&self) -> Result<Session> {
        let mut client = connect(&self.config.socket())?;
        let name = session_name(&self.user);
        let model = self.config.model.binding();
        let tools = SessionTools::Only(self.config.session_tools(&self.user));
        let creation = |history: Vec<ChatMessage>| -> Result<SessionCreation> {
            Ok(SessionCreation {
                name: name.clone(),
                model: model.clone(),
                cwd: Workspace::new(self.config.workspace.clone()).ensure_user(&self.user)?,
                // Kept across restarts, so a conversation continues.
                persistence: PersistenceMode::Durable,
                // Never offered to other hosts.
                visibility: Visibility::HostOnly,
                // The system prompt comes from the context provider on
                // every turn; the session itself carries none.
                history,
                tools: tools.clone(),
                // Commands run with the daemon account's authority; a
                // confined shell needs xshell's sandbox runner first.
                shell: ShellContainment::Ambient,
            })
        };
        let existing = client
            .list()?
            .into_iter()
            .any(|session| session.name == name);
        let snapshot = if !existing {
            client.create(creation(Vec::new())?)?
        } else {
            let snapshot = client.attach(name.clone())?;
            if snapshot.descriptor.tools != tools {
                // A session's tools are fixed for its life, so a session
                // from a build with other tools is replaced by one with
                // today's, keeping its conversation.
                eprintln!(
                    "gateway: replacing {}'s session to give it the current tools",
                    self.user
                );
                client.close(None)?;
                client.create(creation(snapshot.history)?)?
            } else if snapshot.descriptor.model != model {
                // The configured model changed; the conversation carries on
                // with the new one.
                client.update(
                    snapshot.descriptor.id.clone(),
                    model,
                    snapshot.descriptor.cwd.clone(),
                    snapshot.history.clone(),
                )?;
                snapshot
            } else {
                snapshot
            }
        };
        let id = snapshot.descriptor.id;
        // From here on, the daemon's calls for this session are this user's.
        self.directory.register(&id, &self.user);
        // Events of earlier turns are read once and skipped by turn id.
        Ok(Session {
            client,
            id,
            after: 0,
        })
    }
}

/// `text` with the local time it is sent at in front. The time goes in the
/// message, not the system prompt, so that the prompt stays the same from
/// turn to turn and the provider can reuse its cache of the conversation.
pub fn stamped(text: &str, now: chrono::NaiveDateTime) -> String {
    format!(
        "[{}, local time]\n\n{text}",
        now.format("%A %Y-%m-%d %H:%M")
    )
}

/// Connect to the embedded daemon, waiting while it starts.
fn connect(socket: &std::path::Path) -> Result<SessionClient> {
    let started = Instant::now();
    loop {
        match SessionClient::connect(socket, env!("CARGO_PKG_VERSION")) {
            Ok(client) => return Ok(client),
            Err(error) if started.elapsed() >= DAEMON_READY_TIMEOUT => {
                return Err(error).with_context(|| {
                    format!(
                        "the session daemon at {} is not answering",
                        socket.display()
                    )
                });
            }
            Err(_) => thread::sleep(Duration::from_millis(100)),
        }
    }
}

/// Split `text` into pieces of at most `limit` characters, at line breaks
/// where it can, for transports that cap a message's length.
pub fn chunks(text: &str, limit: usize) -> Result<Vec<&str>> {
    if limit == 0 {
        bail!("a message limit of zero cannot hold any text");
    }
    let mut pieces = Vec::new();
    let mut rest = text;
    while rest.chars().count() > limit {
        let hard_end = rest
            .char_indices()
            .nth(limit)
            .map_or(rest.len(), |(index, _)| index);
        // Prefer the last line break in the piece, unless it would leave
        // a piece under half the limit.
        let end = rest[..hard_end]
            .rfind('\n')
            .filter(|&index| rest[..index].chars().count() >= limit / 2)
            .map_or(hard_end, |index| index + 1);
        pieces.push(rest[..end].trim_end_matches('\n'));
        rest = &rest[end..];
    }
    if !rest.is_empty() {
        pieces.push(rest);
    }
    Ok(pieces)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_message_is_stamped_with_the_local_time() {
        let now = chrono::NaiveDate::from_ymd_opt(2026, 11, 23)
            .unwrap()
            .and_hms_opt(9, 5, 0)
            .unwrap();
        assert_eq!(
            stamped("I like tea", now),
            "[Monday 2026-11-23 09:05, local time]\n\nI like tea"
        );
    }

    #[test]
    fn short_text_is_one_piece_and_long_text_breaks_at_lines() {
        assert_eq!(chunks("hello", 10).unwrap(), ["hello"]);
        assert!(chunks("", 10).unwrap().is_empty());
        let text = "first line\nsecond line\nthird line";
        assert_eq!(
            chunks(text, 24).unwrap(),
            ["first line\nsecond line", "third line"]
        );
        // No line break to use: cut at the limit.
        assert_eq!(chunks("abcdefghij", 4).unwrap(), ["abcd", "efgh", "ij"]);
        assert!(chunks("x", 0).is_err());
    }

    #[test]
    fn pieces_never_split_a_character_and_lose_no_text() {
        let text = "é".repeat(25);
        let pieces = chunks(&text, 10).unwrap();
        assert_eq!(pieces.len(), 3);
        assert!(pieces.iter().all(|piece| piece.chars().count() <= 10));
        assert_eq!(pieces.concat(), text);
    }
}
