//! Routes chat messages to each user's session on the daemon and sends the
//! agent's answer back.
//!
//! Every user has one durable session, limited to the memory tools. A user's
//! messages are handled one at a time by that user's own worker thread, with
//! its own connection to the daemon: a daemon connection controls one
//! session, and the client is blocking. Different users' turns run at the
//! same time, up to the daemon's own limit.

use crate::config::{Config, Shell};
use crate::directory::ChatTarget;
use crate::directory::{Directory, session_name};
use crate::models::{HistorySize, Models};
use crate::schedule::{ScheduleStore, Task};
use crate::workspace::Workspace;
use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, mpsc};
use std::thread;
use std::time::{Duration, Instant};
use xshell_core::ChatMessage;
use xshell_execution::{
    ApprovalDecision, ApprovalPolicy, ApprovalSource, Approver, ExecutionEvent, TurnLimits,
};
use xshell_session::{
    PersistenceMode, SessionClient, SessionCreation, SessionEventKind, SessionSkill, SessionTools,
    ShellContainment, TurnInput, Visibility,
};

/// How long a worker waits for the embedded daemon to accept connections.
const DAEMON_READY_TIMEOUT: Duration = Duration::from_secs(30);
/// The most times a chat turn sends a failed model request again. Each try
/// waits longer than the last, so more would leave someone waiting for
/// minutes on a model that is down.
const CHAT_PROVIDER_RETRIES: usize = 3;
/// What a user is told when the turn they cancelled has stopped.
const CANCELLED_REPLY: &str = "(Stopped.)";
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
    /// The text, which may be empty when files were sent.
    pub text: String,
    /// Files sent with the message, not yet fetched.
    pub attachments: Vec<Attachment>,
}

impl Inbound {
    /// A message of text alone.
    pub fn text(service: Service, sender: &str, chat: &str, text: &str) -> Self {
        Self {
            service,
            sender: sender.to_owned(),
            chat: chat.to_owned(),
            text: text.to_owned(),
            attachments: Vec::new(),
        }
    }
}

/// A file sent with a message, as the service describes it. Only the
/// sender's own worker fetches it ([`Transport::fetch`]), and only when it
/// will be passed on, so nothing from an unknown account is downloaded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Attachment {
    /// The service's id for the file.
    pub id: String,
    /// The file's name, for the agent and for messages to the user.
    pub name: String,
    /// The media type, when the service gives one.
    pub mime: Option<String>,
    /// The size in bytes, when the service gives one.
    pub size: Option<u64>,
}

impl Attachment {
    /// Whether this may be an image. A file of unknown type is tried: the
    /// daemon decodes every image itself and refuses what isn't one.
    pub fn may_be_image(&self) -> bool {
        self.mime
            .as_deref()
            .is_none_or(|mime| mime.starts_with("image/"))
    }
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
    /// Post `text` as a message that [`edit`](Self::edit) and
    /// [`delete`](Self::delete) can change later, and return its id. `None`,
    /// and nothing posted, on a service that cannot edit messages.
    async fn post(&self, _chat: &str, _text: &str) -> Result<Option<String>> {
        Ok(None)
    }
    /// Replace the text of a message [`post`](Self::post) returned.
    async fn edit(&self, _chat: &str, _id: &str, _text: &str) -> Result<()> {
        Ok(())
    }
    /// Remove a message [`post`](Self::post) returned.
    async fn delete(&self, _chat: &str, _id: &str) -> Result<()> {
        Ok(())
    }
    /// Send `file` into `chat`, shown as what it is where the service can.
    async fn send_file(&self, _chat: &str, _file: &crate::media::OutgoingFile) -> Result<()> {
        bail!("{} cannot send files", self.service())
    }
    /// The contents of a file a message came with, at most `limit` bytes.
    async fn fetch(&self, attachment: &Attachment, limit: u64) -> Result<Vec<u8>> {
        let _ = limit;
        bail!(
            "{} cannot fetch attachments, so {} was not fetched",
            self.service(),
            attachment.name
        )
    }
}

/// The most images one message passes on.
pub const MAX_IMAGES_PER_MESSAGE: usize = 10;
/// The largest image passed on: what the daemon accepts.
pub const MAX_IMAGE_BYTES: u64 = xshell_session::MAX_UPLOAD_IMAGE_BYTES;

/// A message's images, as a turn carries them from one model's try to the
/// next: fetched and stored in the session once, on the first model that
/// can see them.
struct Images {
    service: Service,
    /// The attachments that may be images.
    pending: Vec<Attachment>,
    /// Their references, once stored in the session.
    stored: Option<Vec<xshell_core::ImageRef>>,
    /// What the user is told about attachments that were not passed on.
    notes: Vec<String>,
}

impl Images {
    /// Sort a message's attachments: the images that will be passed on,
    /// and a note for each that won't.
    fn of(message: &Inbound) -> Self {
        let mut pending = Vec::new();
        let mut notes = Vec::new();
        let mut others = Vec::new();
        let mut extra = 0;
        for attachment in &message.attachments {
            if !attachment.may_be_image() {
                others.push(attachment.name.clone());
            } else if attachment.size.is_some_and(|size| size > MAX_IMAGE_BYTES) {
                notes.push(format!(
                    "({} is too large to look at; the limit is {} MB.)",
                    attachment.name,
                    MAX_IMAGE_BYTES / (1024 * 1024)
                ));
            } else if pending.len() == MAX_IMAGES_PER_MESSAGE {
                extra += 1;
            } else {
                pending.push(attachment.clone());
            }
        }
        if !others.is_empty() {
            notes.push(format!(
                "({} not passed on: only images are, for now.)",
                match others.as_slice() {
                    [one] => format!("{one} was"),
                    many => format!("{} were", many.join(", ")),
                }
            ));
        }
        if extra > 0 {
            notes.push(format!(
                "(Only the first {MAX_IMAGES_PER_MESSAGE} images were passed on, not the other \
{extra}.)"
            ));
        }
        Self {
            service: message.service,
            pending,
            stored: None,
            notes,
        }
    }
}

/// The transports a gateway runs on, by service.
pub type Transports = Arc<BTreeMap<Service, Arc<dyn Transport>>>;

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
        models: Arc<Models>,
        transports: impl IntoIterator<Item = Arc<dyn Transport>>,
    ) -> Result<Self> {
        let mut by_service = BTreeMap::new();
        for transport in transports {
            let service = transport.service();
            if by_service.insert(service, transport).is_some() {
                bail!("two transports for {service}");
            }
        }
        let transports = Arc::new(by_service);
        // Tools that send to a chat reach the transports through it.
        directory.set_transports(Arc::clone(&transports));
        Ok(Self {
            dispatcher: Arc::new(Dispatcher {
                config,
                directory,
                models,
                transports,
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
    models: Arc<Models>,
    transports: Transports,
    /// The gateway's async runtime, set when it starts running.
    runtime: OnceLock<tokio::runtime::Handle>,
    workers: Mutex<HashMap<String, WorkerHandle>>,
}

struct WorkerHandle {
    jobs: mpsc::Sender<Job>,
    /// Jobs queued or running, so the scheduler can tell a busy user.
    pending: Arc<AtomicUsize>,
    control: Arc<Control>,
}

/// What the dispatcher and a user's worker share about the turn running.
#[derive(Default)]
struct Control {
    /// When the running turn started, if one is running.
    running: Mutex<Option<Instant>>,
    /// Set by `!cancel`; the worker cancels its turn and clears it.
    cancel: AtomicBool,
}

impl Control {
    fn running_for(&self) -> Option<Duration> {
        self.running
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .map(|started| started.elapsed())
    }

    fn set_running(&self, running: bool) {
        *self
            .running
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = running.then(Instant::now);
        self.cancel.store(false, Ordering::Release);
    }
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
        // A command is answered at once while the user's turn is running,
        // rather than waiting behind it: that is when `!cancel` is needed,
        // and `!model` and `!status` should not take as long as the turn.
        if let Some(command) = Command::parse(&message.text)
            && let Some(control) = self.control(&user.name)
            && let Some(running) = control.running_for()
        {
            let reply = self.while_running(&user.name, command, &control, running);
            if let Err(error) = transport.send(&message.chat, &reply).await {
                eprintln!("gateway: cannot answer {}: {error:#}", user.name);
            }
            return;
        }
        self.enqueue(&user.name, Job::Chat(message));
    }

    fn control(&self, user: &str) -> Option<Arc<Control>> {
        self.workers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(user)
            .map(|handle| Arc::clone(&handle.control))
    }

    /// The answer to `command` while `user`'s turn has run for `running`.
    fn while_running(
        &self,
        user: &str,
        command: Command,
        control: &Control,
        running: Duration,
    ) -> String {
        match command {
            Command::Cancel => {
                control.cancel.store(true, Ordering::Release);
                "Stopping what I'm working on.".to_owned()
            }
            Command::Model(None) => model_reply(&self.config, &self.models, user),
            Command::Model(Some(name)) => {
                let current = self.models.current(user);
                match choose_model(&self.config, &self.models, user, &name) {
                    Ok(reply) => format!(
                        "{reply} The answer I'm working on now comes from {current}; your next \
message goes to {name}."
                    ),
                    Err(reply) => reply,
                }
            }
            Command::Status => format!(
                "{}\nWorking on your message: running for {}s.",
                self.models.describe(user),
                running.as_secs()
            ),
        }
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
            let control = Arc::new(Control::default());
            let worker = Worker {
                control: Arc::clone(&control),
                user: user.to_owned(),
                config: Arc::clone(&self.config),
                directory: Arc::clone(&self.directory),
                models: Arc::clone(&self.models),
                transports: Arc::clone(&self.transports),
                runtime: runtime.clone(),
                pending: Arc::clone(&pending),
                session: None,
                notice: None,
                progress: None,
            };
            thread::Builder::new()
                .name(format!("chat-{user}"))
                .spawn(move || worker.run(queue))
                .expect("cannot start a user's worker thread");
            WorkerHandle {
                jobs,
                pending,
                control,
            }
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
    models: Arc<Models>,
    transports: Transports,
    runtime: tokio::runtime::Handle,
    pending: Arc<AtomicUsize>,
    session: Option<Session>,
    /// Something to tell the user with their next answer.
    notice: Option<String>,
    /// What the chat shows while a turn it asked for runs.
    progress: Option<crate::progress::Progress>,
    /// Shared with the dispatcher: whether a turn runs, and `!cancel`.
    control: Arc<Control>,
}

struct Session {
    client: SessionClient,
    id: String,
    /// The last event sequence this worker has read.
    after: u64,
    /// The name of the model the session is bound to.
    model: String,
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
    Answer {
        text: String,
        /// Which model answered, when it is not the one the user chose.
        note: Option<String>,
    },
    /// The turn failed or was cancelled; the reason is in the log.
    Failed,
    /// The user stopped it with `!cancel`.
    Cancelled,
}

/// How one model's try at a turn ended.
enum Attempt {
    Answer(String),
    Failed {
        /// Whether another model may try: the turn failed before any tool
        /// was asked for, so xshell rolled it back, and not because of a
        /// limit.
        retryable: bool,
    },
    /// Stopped by the user's `!cancel`: not tried on another model.
    Cancelled,
}

/// A message to the gateway itself rather than the agent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    /// `!model`: which model, and which others; `!model NAME`: switch.
    Model(Option<String>),
    /// `!status`: the model and the conversation's size.
    Status,
    /// `!cancel`: stop the turn that is running.
    Cancel,
}

/// How a chat turn is approved and limited, for a user with `shell`.
fn chat_policy(shell: Option<Shell>) -> (ApprovalPolicy, TurnLimits) {
    let (approval, limits) = match shell {
        // An unrestricted shell runs commands without asking, and gets the
        // long limits that builds and test suites need.
        Some(Shell::Unrestricted) => (ApprovalPolicy::Auto, TurnLimits::relaxed()),
        // Other sessions hold only tools that need no approval. `ask` is
        // still the right mode: anything that would prompt is denied, since
        // nobody is at a terminal to answer.
        None => (ApprovalPolicy::Ask, TurnLimits::default()),
    };
    // Someone is waiting in a chat: a model that is down should fail the
    // turn in seconds, not after many longer and longer waits.
    let limits = TurnLimits {
        provider_retries: CHAT_PROVIDER_RETRIES,
        ..limits
    };
    (approval, limits)
}

/// `!model`: which model `user` is on, and which others they can use.
fn model_reply(config: &Config, models: &Models, user: &str) -> String {
    let current = models.current(user);
    let others: Vec<String> = config
        .models_for(user)
        .into_iter()
        .filter(|name| *name != current)
        .collect();
    let mut reply = format!("You're talking with {}.", models.label(&current));
    if others.is_empty() {
        reply.push_str(" It's the only model set up for you.");
    } else {
        reply.push_str(&format!(
            " You can switch to {} with !model NAME.",
            others.join(", ")
        ));
    }
    reply
}

/// `!model NAME`: record that `user` talks with `name` from now on. `Err`
/// is the reply when they can't, or already do.
fn choose_model(
    config: &Config,
    models: &Models,
    user: &str,
    name: &str,
) -> std::result::Result<String, String> {
    let allowed = config.models_for(user);
    if !allowed.iter().any(|model| model == name) {
        return Err(format!(
            "There's no model called {name} for you. You can use {}.",
            allowed.join(", ")
        ));
    }
    let previous = models.current(user);
    if name == previous {
        return Err(format!(
            "You're already talking with {}.",
            models.label(name)
        ));
    }
    if let Err(error) = models.choose(user, name) {
        eprintln!("gateway: cannot keep {user}'s model choice: {error:#}");
        return Err(FAILED_REPLY.to_owned());
    }
    let mut reply = format!(
        "Switched to {}. The conversation carries on where it was.",
        models.label(name)
    );
    let window = |model: &str| models.model(model).and_then(|model| model.context_tokens);
    if let (Some(before), Some(after)) = (window(&previous), window(name))
        && after < before
    {
        reply.push_str(&format!(
            " {name} has a smaller context window than {previous}, so it may see less of the \
earlier conversation."
        ));
    }
    Ok(reply)
}

impl Command {
    /// `text` as a command, if it is one. Commands start with `!`, since
    /// Mattermost keeps `/` for its own; Telegram's `/model` also works,
    /// with or without the bot's name after an `@`.
    pub fn parse(text: &str) -> Option<Self> {
        let text = text.trim();
        let (word, rest) = text
            .split_once(char::is_whitespace)
            .map_or((text, ""), |(word, rest)| (word, rest.trim()));
        let word = word
            .strip_prefix('!')
            .or_else(|| word.strip_prefix('/'))?
            .split('@')
            .next()?
            .to_ascii_lowercase();
        match word.as_str() {
            "model" => Some(Self::Model((!rest.is_empty()).then(|| rest.to_lowercase()))),
            "status" if rest.is_empty() => Some(Self::Status),
            "cancel" | "stop" if rest.is_empty() => Some(Self::Cancel),
            _ => None,
        }
    }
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
                let to = Destination::Chat(message.service, message.chat.clone());
                if let Some(command) = Command::parse(&message.text) {
                    return Some((to, self.command(command)));
                }
                self.directory.set_chat(
                    &self.user,
                    ChatTarget::Chat(message.service, message.chat.clone()),
                );
                self.progress = self.progress(message.service, &message.chat);
                let mut images = Images::of(&message);
                let outcome = self.turn(&message.text, Some(&mut images));
                if let Some(progress) = self.progress.take() {
                    progress.finish();
                }
                let reply = match outcome {
                    Outcome::Answer { text, note } => {
                        let notes: Vec<String> = note.into_iter().chain(images.notes).collect();
                        self.with_notes(text, (!notes.is_empty()).then(|| notes.join("\n")))
                    }
                    Outcome::Failed => FAILED_REPLY.to_owned(),
                    Outcome::Cancelled => CANCELLED_REPLY.to_owned(),
                };
                Some((to, reply))
            }
            Job::Heartbeat => {
                let chat = home()?;
                if let Destination::Home(service, account) = &chat {
                    self.directory
                        .set_chat(&self.user, ChatTarget::Home(*service, account.clone()));
                }
                let workspace = Workspace::new(self.config.workspace.clone());
                let prompt = match crate::heartbeat::prompt(&workspace, &self.user) {
                    Ok(prompt) => prompt?,
                    Err(error) => {
                        eprintln!("gateway: {}'s heartbeat: {error:#}", self.user);
                        return None;
                    }
                };
                // A failed heartbeat is not worth a message; it is logged.
                match self.turn(&prompt, None) {
                    Outcome::Answer { text, note } => crate::heartbeat::visible(&text)
                        .map(|text| (chat, self.with_notes(text, note))),
                    Outcome::Failed | Outcome::Cancelled => None,
                }
            }
            Job::Scheduled(task) => {
                let chat = home()?;
                if let Destination::Home(service, account) = &chat {
                    self.directory
                        .set_chat(&self.user, ChatTarget::Home(*service, account.clone()));
                }
                let prompt = format!(
                    "[Scheduled task {}, which you set up for {} on {}. This is not a new \
message from them; your answer will be sent to them.]\n\n{}",
                    task.id, self.user, task.created, task.prompt
                );
                let reply = match self.turn(&prompt, None) {
                    Outcome::Answer { text, note } => self.with_notes(text, note),
                    Outcome::Failed | Outcome::Cancelled => format!(
                        "Sorry, your scheduled task {} couldn't run: {}",
                        task.id, task.prompt
                    ),
                };
                Some((chat, reply))
            }
        }
    }

    /// Show in `chat` that a turn is running, and what it is doing.
    fn progress(&self, service: Service, chat: &str) -> Option<crate::progress::Progress> {
        let transport = Arc::clone(self.transports.get(&service)?);
        let model = self.models.resolve(&self.user).0;
        Some(crate::progress::Progress::start(
            &self.runtime,
            transport,
            chat.to_owned(),
            model,
            crate::progress::Pace::default(),
        ))
    }

    /// `text` with what the user should be told after it.
    fn with_notes(&mut self, text: String, note: Option<String>) -> String {
        let notes: Vec<String> = self.notice.take().into_iter().chain(note).collect();
        match notes.is_empty() {
            true => text,
            false => format!("{text}\n\n{}", notes.join("\n")),
        }
    }

    /// Answer a command, without the agent.
    fn command(&mut self, command: Command) -> String {
        let reply = match command {
            Command::Status => {
                // Measure the conversation now, if the daemon can be reached;
                // otherwise report what the last turn left.
                if let Err(error) = self.measure() {
                    eprintln!(
                        "gateway: cannot measure {}'s conversation: {error:#}",
                        self.user
                    );
                    self.session = None;
                }
                self.models.describe(&self.user)
            }
            Command::Model(None) => model_reply(&self.config, &self.models, &self.user),
            Command::Model(Some(name)) => self.switch(&name),
            Command::Cancel => "Nothing is running.".to_owned(),
        };
        self.with_notes(reply, None)
    }

    /// `!model NAME`: put the user on `name` from now on.
    fn switch(&mut self, name: &str) -> String {
        let reply = match choose_model(&self.config, &self.models, &self.user, name) {
            Ok(reply) => reply,
            Err(reply) => return reply,
        };
        // Rebind now, so that a problem is logged here; the next turn
        // tries again either way.
        if let Err(error) = self.bind(name) {
            eprintln!(
                "gateway: cannot move {}'s conversation to {name}: {error:#}",
                self.user
            );
            self.session = None;
        }
        reply
    }

    /// Bind the session to the model called `name`, keeping its
    /// conversation, opening the session first if need be.
    fn bind(&mut self, name: &str) -> Result<()> {
        if self.session.is_none() {
            self.session = Some(self.open_session()?);
        }
        let session = self.session.as_mut().expect("the session was just opened");
        if session.model == name {
            return Ok(());
        }
        let binding = self
            .config
            .binding(name)
            .with_context(|| format!("there is no model {name}"))?;
        let snapshot = session.client.snapshot(session.id.clone())?;
        session.client.update(
            session.id.clone(),
            binding,
            snapshot.descriptor.cwd,
            snapshot.history,
        )?;
        session.model = name.to_owned();
        Ok(())
    }

    /// Record the size of the conversation as it is now.
    fn measure(&mut self) -> Result<()> {
        if self.session.is_none() {
            self.session = Some(self.open_session()?);
        }
        let session = self.session.as_mut().expect("the session was just opened");
        let history = session.client.snapshot(session.id.clone())?.history;
        self.models.record(&self.user, |activity| {
            activity.history = Some(HistorySize::of(&history));
        });
        Ok(())
    }

    /// Run one turn for `text` on the user's model, or on its fallbacks if
    /// it fails before doing anything. A failure to reach the daemon is
    /// logged and reported as a failed turn, and the connection is reopened
    /// next time.
    ///
    /// `images` are the message's, if it has any. A model that can see
    /// images gets them; one that can't is told they were sent, and the user
    /// is told which of their models can.
    fn turn(&mut self, text: &str, images: Option<&mut Images>) -> Outcome {
        self.control.set_running(true);
        let outcome = self.turn_on_models(text, images);
        self.control.set_running(false);
        outcome
    }

    fn turn_on_models(&mut self, text: &str, mut images: Option<&mut Images>) -> Outcome {
        let chosen = self.models.current(&self.user);
        let allowed = self.config.models_for(&self.user);
        let mut model = chosen.clone();
        let mut tried = Vec::new();
        loop {
            tried.push(model.clone());
            let mut unseen = None;
            let attempt = self.bind(&model).and_then(|()| {
                let (message, refs, note) = self.prepare(text, &model, images.as_deref_mut());
                unseen = note;
                self.try_turn(&message, refs)
            });
            match attempt {
                Ok(Attempt::Answer(text)) => {
                    let fell_back_from = (model != chosen).then(|| chosen.clone());
                    let notes: Vec<String> = fell_back_from
                        .as_ref()
                        .map(|from| format!("(answered by {model}: {from} was unavailable)"))
                        .into_iter()
                        .chain(unseen)
                        .collect();
                    let note = (!notes.is_empty()).then(|| notes.join("\n"));
                    self.models.record(&self.user, |activity| {
                        activity.answered_by = Some(model.clone());
                        activity.fell_back_from = fell_back_from;
                    });
                    return Outcome::Answer { text, note };
                }
                Ok(Attempt::Cancelled) => return Outcome::Cancelled,
                Ok(Attempt::Failed { retryable }) => {
                    let fallback = self
                        .models
                        .model(&model)
                        .and_then(|model| model.fallback.clone())
                        .filter(|next| allowed.contains(next) && !tried.contains(next));
                    match fallback {
                        Some(next) if retryable => {
                            eprintln!(
                                "gateway: {}'s turn failed on {model}; trying {next}",
                                self.user
                            );
                            model = next;
                        }
                        _ => return Outcome::Failed,
                    }
                }
                Err(error) => {
                    eprintln!("gateway: {}'s turn failed: {error:#}", self.user);
                    self.session = None;
                    return Outcome::Failed;
                }
            }
        }
    }

    /// The message for a turn on `model`, the images it carries, and what
    /// to tell the user when `model` can't see them.
    fn prepare(
        &mut self,
        text: &str,
        model: &str,
        images: Option<&mut Images>,
    ) -> (String, Vec<xshell_core::ImageRef>, Option<String>) {
        let Some(images) = images.filter(|images| !images.pending.is_empty()) else {
            return (text.to_owned(), Vec::new(), None);
        };
        let mut message = match text.trim().is_empty() {
            true => "(No message, only what is attached.)".to_owned(),
            false => text.to_owned(),
        };
        if !self.can_see_images(model) {
            let names: Vec<&str> = images
                .pending
                .iter()
                .map(|image| image.name.as_str())
                .collect();
            message.push_str(&format!(
                "\n\n[{} attached {}, which you can't see: this model doesn't take images.]",
                self.user,
                names.join(", ")
            ));
            return (message, Vec::new(), Some(self.unseen_note(model)));
        }
        if images.stored.is_none() {
            let stored = self.store(images);
            images.stored = Some(stored);
        }
        (message, images.stored.clone().unwrap_or_default(), None)
    }

    fn can_see_images(&self, model: &str) -> bool {
        self.config
            .model_named(model)
            .is_some_and(|model| model.vision)
    }

    /// What the user is told when `model` couldn't see their images.
    fn unseen_note(&self, model: &str) -> String {
        let seeing: Vec<String> = self
            .config
            .models_for(&self.user)
            .into_iter()
            .filter(|name| self.can_see_images(name))
            .collect();
        match seeing.as_slice() {
            [] => format!("({model} can't see images, and none of your models can.)"),
            [one] => format!("({model} can't see images. {one} can: switch with !model {one}.)"),
            many => format!(
                "({model} can't see images. These can: {}. Switch with !model NAME.)",
                many.join(", ")
            ),
        }
    }

    /// Fetch `images` and store them in the session, which is open. One
    /// that cannot be fetched or is not an image is left out, and the user
    /// is told.
    fn store(&mut self, images: &mut Images) -> Vec<xshell_core::ImageRef> {
        let mut stored = Vec::new();
        let transport = match self.transport(images.service) {
            Ok(transport) => Arc::clone(transport),
            Err(error) => {
                eprintln!("gateway: cannot fetch {}'s images: {error:#}", self.user);
                images
                    .notes
                    .push("(I couldn't fetch the images.)".to_owned());
                return stored;
            }
        };
        let Some(session) = self.session.as_mut() else {
            return stored;
        };
        for image in &images.pending {
            let result = self
                .runtime
                .block_on(transport.fetch(image, MAX_IMAGE_BYTES))
                .and_then(|bytes| {
                    session
                        .client
                        .upload_image(session.id.clone(), &bytes, image.name.clone())
                });
            match result {
                Ok(reference) => stored.push(reference),
                Err(error) => {
                    eprintln!(
                        "gateway: cannot pass on {}'s attachment {:?}: {error:#}",
                        self.user, image.name
                    );
                    images
                        .notes
                        .push(format!("(I couldn't open {} as an image.)", image.name));
                }
            }
        }
        stored
    }

    /// Run one turn for `text` on the session's current model, with the
    /// images, already stored in the session.
    fn try_turn(&mut self, text: &str, images: Vec<xshell_core::ImageRef>) -> Result<Attempt> {
        let session = self.session.as_mut().context("no session is open")?;
        let (approval, limits) = chat_policy(self.config.shell(&self.user));
        let turn_id = session.client.submit_with_limits(
            session.id.clone(),
            TurnInput::Agent {
                message: stamped(text, crate::schedule::local_now()),
                images,
            },
            approval,
            Some(limits),
            None,
        )?;
        let mut answer = None;
        // Whether a tool was asked for: then the turn may have done
        // something, and is not tried again on another model.
        let mut acted = false;
        let mut usage = None;
        let mut cancelling = false;
        loop {
            if !cancelling && self.control.cancel.swap(false, Ordering::AcqRel) {
                cancelling = true;
                session.client.cancel(session.id.clone(), turn_id.clone())?;
            }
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
                        ExecutionEvent::ToolRequested { call } => {
                            acted = true;
                            if let Some(progress) = &self.progress {
                                progress.tool(&call);
                            }
                        }
                        ExecutionEvent::ProviderRetry {
                            attempt,
                            limit,
                            delay_ms,
                            reason,
                        } => {
                            eprintln!(
                                "gateway: {}'s turn {turn_id}: model request failed, retry \
{attempt} of {limit} in {delay_ms} ms: {reason}",
                                self.user
                            );
                            if let Some(progress) = &self.progress {
                                progress.retry(attempt, limit, Duration::from_millis(delay_ms));
                            }
                        }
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
                    SessionEventKind::TurnSummary { usage: summary, .. } => {
                        usage = summary.map(|summary| summary.tokens);
                    }
                    SessionEventKind::TurnCompleted => {
                        let history = session.client.snapshot(session.id.clone())?.history;
                        self.models.record(&self.user, |activity| {
                            activity.history = Some(HistorySize::of(&history));
                            activity.last_turn_tokens = usage;
                        });
                        return Ok(match answer.filter(|answer| !answer.trim().is_empty()) {
                            Some(answer) => Attempt::Answer(answer),
                            None => {
                                eprintln!(
                                    "gateway: {}'s turn {turn_id} ended with no answer",
                                    self.user
                                );
                                Attempt::Failed { retryable: false }
                            }
                        });
                    }
                    SessionEventKind::TurnFailed { message, reason } => {
                        eprintln!("gateway: {}'s turn {turn_id} failed: {message}", self.user);
                        return Ok(Attempt::Failed {
                            retryable: reason.is_none() && !acted,
                        });
                    }
                    SessionEventKind::TurnCancelled => {
                        eprintln!("gateway: {}'s turn {turn_id} was cancelled", self.user);
                        return Ok(match cancelling {
                            true => Attempt::Cancelled,
                            false => Attempt::Failed { retryable: false },
                        });
                    }
                    _ => {}
                }
            }
        }
    }

    /// Connect to the daemon and attach this user's session, creating it the
    /// first time and bringing an older one up to date.
    fn open_session(&mut self) -> Result<Session> {
        let mut client = connect(&self.config.socket())?;
        let name = session_name(&self.user);
        let (model_name, withdrawn) = self.models.resolve(&self.user);
        if let Some(withdrawn) = withdrawn {
            self.notice = Some(format!(
                "({withdrawn} is no longer available to you, so you're talking with \
{model_name} now.)"
            ));
        }
        let model = self
            .config
            .binding(&model_name)
            .with_context(|| format!("there is no model {model_name}"))?;
        let tools = SessionTools::Only(self.config.session_tools(&self.user));
        let skills = available_skills(&mut client, &self.user, &self.config.skills_for(&self.user));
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
                // The daemon pins each to the version that is current now.
                skills: skills.iter().map(|(name, _)| name.clone()).collect(),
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
            } else if !same_skills(&snapshot.descriptor.skills, &skills) {
                // Skills are pinned for a session's life too: when the
                // user's list changes, or the operator installs a newer
                // version, the conversation moves to a session with them.
                eprintln!(
                    "gateway: replacing {}'s session to give it the current skills",
                    self.user
                );
                client.close(None)?;
                client.create(creation(snapshot.history)?)?
            } else if snapshot.descriptor.model != model {
                // The user's model, or its configuration, changed; the
                // conversation carries on with it.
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
            model: model_name,
        })
    }
}

/// Of the skills `wanted`, those installed and usable now, each with the
/// manifest hash of its current version. A skill that is not is left out,
/// with a warning in the log, so one missing skill does not leave the user
/// without a session.
fn available_skills(
    client: &mut SessionClient,
    user: &str,
    wanted: &[String],
) -> Vec<(String, String)> {
    if wanted.is_empty() {
        return Vec::new();
    }
    let installed = match client.skill_list() {
        Ok(installed) => installed,
        Err(error) => {
            eprintln!("gateway: {user}'s skills are left out: {error:#}");
            return Vec::new();
        }
    };
    wanted
        .iter()
        .filter_map(|name| {
            let current = installed
                .iter()
                .find(|skill| skill.current && &skill.name == name && skill.status.is_ok());
            match current {
                Some(skill) => Some((name.clone(), skill.manifest_sha256.clone())),
                None => {
                    eprintln!(
                        "gateway: {user}'s skill {name} is not installed or cannot be used, so it \
is left out"
                    );
                    None
                }
            }
        })
        .collect()
}

/// Whether a session's pinned skills are exactly `available`, in order.
pub fn same_skills(pinned: &[SessionSkill], available: &[(String, String)]) -> bool {
    pinned.len() == available.len()
        && pinned
            .iter()
            .zip(available)
            .all(|(skill, (name, hash))| &skill.name == name && &skill.manifest_sha256 == hash)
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

/// Read `response`'s body, refusing more than `limit` bytes.
pub async fn read_bounded(response: &mut reqwest::Response, limit: u64) -> Result<Vec<u8>> {
    if response
        .content_length()
        .is_some_and(|length| length > limit)
    {
        bail!("the file is larger than {limit} bytes");
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(reqwest::Error::without_url)
        .context("the download failed")?
    {
        bytes.extend_from_slice(&chunk);
        if bytes.len() as u64 > limit {
            bail!("the file is larger than {limit} bytes");
        }
    }
    Ok(bytes)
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
    fn a_chat_turn_tries_a_failed_model_request_three_times_more_at_most() {
        for shell in [None, Some(Shell::Unrestricted)] {
            let (_, limits) = chat_policy(shell);
            assert_eq!(limits.provider_retries, 3, "{shell:?}");
        }
        // The shell still gets the long limits for builds.
        let (approval, limits) = chat_policy(Some(Shell::Unrestricted));
        assert_eq!(approval, ApprovalPolicy::Auto);
        assert_eq!(limits.wall_time, TurnLimits::relaxed().wall_time);
        assert_eq!(chat_policy(None).0, ApprovalPolicy::Ask);
    }

    #[test]
    fn cancel_and_stop_are_commands() {
        assert!(matches!(Command::parse("!cancel"), Some(Command::Cancel)));
        assert!(matches!(
            Command::parse("/stop@jarvis_bot"),
            Some(Command::Cancel)
        ));
        assert!(Command::parse("!cancel everything").is_none());
    }

    #[test]
    fn a_session_keeps_its_skills_only_while_they_are_what_the_user_should_have() {
        let skill = |name: &str, hash: &str| SessionSkill {
            name: name.into(),
            version: "1".into(),
            manifest_sha256: hash.into(),
            signer: "alice@example.com".into(),
            description: "A skill.".into(),
            scripts: Vec::new(),
        };
        let pinned = [skill("yapcad", "aa"), skill("voron", "bb")];
        let available = |list: &[(&str, &str)]| -> Vec<(String, String)> {
            list.iter()
                .map(|(name, hash)| ((*name).to_owned(), (*hash).to_owned()))
                .collect()
        };
        assert!(same_skills(
            &pinned,
            &available(&[("yapcad", "aa"), ("voron", "bb")])
        ));
        // A newer version, a skill more or less, another order.
        assert!(!same_skills(
            &pinned,
            &available(&[("yapcad", "cc"), ("voron", "bb")])
        ));
        assert!(!same_skills(&pinned, &available(&[("yapcad", "aa")])));
        assert!(!same_skills(
            &pinned,
            &available(&[("yapcad", "aa"), ("voron", "bb"), ("wbs", "dd")])
        ));
        assert!(!same_skills(
            &pinned,
            &available(&[("voron", "bb"), ("yapcad", "aa")])
        ));
        assert!(same_skills(&[], &[]));
    }

    #[test]
    fn a_message_s_images_are_sorted_from_what_is_not_passed_on() {
        let file = |name: &str, mime: Option<&str>, size: Option<u64>| Attachment {
            id: name.into(),
            name: name.into(),
            mime: mime.map(str::to_owned),
            size,
        };
        let mut message = Inbound::text(Service::Telegram, "1", "1", "look");
        message.attachments = vec![
            file("a.png", Some("image/png"), Some(10)),
            file("b.pdf", Some("application/pdf"), None),
            file("c.txt", Some("text/plain"), None),
            file("huge.jpg", Some("image/jpeg"), Some(MAX_IMAGE_BYTES + 1)),
            file("unknown", None, None),
        ];
        message.attachments.extend(
            (0..MAX_IMAGES_PER_MESSAGE).map(|index| file(&format!("{index}.png"), None, None)),
        );
        let images = Images::of(&message);
        let names: Vec<&str> = images
            .pending
            .iter()
            .map(|image| image.name.as_str())
            .collect();
        assert_eq!(names.len(), MAX_IMAGES_PER_MESSAGE);
        assert_eq!(names[..3], ["a.png", "unknown", "0.png"]);
        assert_eq!(
            images.notes,
            [
                "(huge.jpg is too large to look at; the limit is 20 MB.)",
                "(b.pdf, c.txt were not passed on: only images are, for now.)",
                "(Only the first 10 images were passed on, not the other 2.)",
            ]
        );
        assert!(
            Images::of(&Inbound::text(Service::Telegram, "1", "1", "hi"))
                .pending
                .is_empty()
        );
    }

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
    fn commands_start_with_a_bang_or_a_slash_and_anything_else_is_for_the_agent() {
        assert_eq!(Command::parse("!model"), Some(Command::Model(None)));
        assert_eq!(
            Command::parse("  !Model  Small "),
            Some(Command::Model(Some("small".into())))
        );
        assert_eq!(
            Command::parse("/model@sybil_bot bg10"),
            Some(Command::Model(Some("bg10".into())))
        );
        assert_eq!(Command::parse("!status"), Some(Command::Status));
        assert_eq!(Command::parse("/status"), Some(Command::Status));
        for text in [
            "model",
            "!models",
            "!status please",
            "Hi! model trains are fun",
            "",
            "!",
        ] {
            assert_eq!(Command::parse(text), None, "{text:?}");
        }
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
