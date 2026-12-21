//! What a chat shows while a turn runs: a typing indicator, renewed until
//! the answer is sent, and a status message that says what the agent is
//! doing, edited in place and removed when the answer arrives.
//!
//! The status message appears only once there is something to say (a tool
//! call, a retry) or the turn has run for a while, so a quick answer comes
//! without one. It is posted only on services that can edit and delete
//! messages. It never quotes a provider's error: those go to the log.

use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::mpsc;
use xshell_core::ToolCall;

use crate::gateway::Transport;

/// How often a typing indicator is renewed; the services show one for about
/// five seconds.
const TYPING_EVERY: Duration = Duration::from_secs(4);
/// How long a turn runs before a status message says it is still working.
const SHOW_AFTER: Duration = Duration::from_secs(8);
/// The least time between two edits of the status message, so a burst of
/// tool calls does not hit a service's rate limit.
const EDIT_EVERY: Duration = Duration::from_secs(2);
/// The steps the status message lists, most recent last.
const MAX_STEPS: usize = 5;
/// The longest a shell command is shown.
const MAX_COMMAND_CHARS: usize = 60;

/// When the status message appears and how often it changes.
#[derive(Clone, Copy, Debug)]
pub struct Pace {
    pub typing_every: Duration,
    pub show_after: Duration,
    pub edit_every: Duration,
}

impl Default for Pace {
    fn default() -> Self {
        Self {
            typing_every: TYPING_EVERY,
            show_after: SHOW_AFTER,
            edit_every: EDIT_EVERY,
        }
    }
}

enum Update {
    Step(String),
    Retry {
        attempt: usize,
        limit: usize,
        delay: Duration,
    },
    Done,
}

/// A turn's progress in one chat. Report steps as they happen and call
/// [`finish`](Self::finish) before sending the answer.
pub struct Progress {
    updates: mpsc::UnboundedSender<Update>,
    task: tokio::task::JoinHandle<()>,
    runtime: tokio::runtime::Handle,
}

impl Progress {
    pub fn start(
        runtime: &tokio::runtime::Handle,
        transport: Arc<dyn Transport>,
        chat: String,
        model: String,
        pace: Pace,
    ) -> Self {
        let (updates, received) = mpsc::unbounded_channel();
        let task = runtime.spawn(show(transport, chat, model, pace, received));
        Self {
            updates,
            task,
            runtime: runtime.clone(),
        }
    }

    /// The agent asked for a tool.
    pub fn tool(&self, call: &ToolCall) {
        let _ = self.updates.send(Update::Step(describe(call)));
    }

    /// The model's request failed and will be sent again after `delay`.
    pub fn retry(&self, attempt: usize, limit: usize, delay: Duration) {
        let _ = self.updates.send(Update::Retry {
            attempt,
            limit,
            delay,
        });
    }

    /// Stop the typing indicator and remove the status message. Returns when
    /// it is gone, so the answer is not sent while it is still there.
    pub fn finish(self) {
        let _ = self.updates.send(Update::Done);
        let task = self.task;
        let _ = self.runtime.block_on(async {
            match tokio::time::timeout(Duration::from_secs(10), task).await {
                Ok(joined) => joined.ok(),
                Err(_) => None,
            }
        });
    }
}

#[derive(Default)]
struct Status {
    steps: Vec<String>,
    /// The retry's number, the limit, and how long it waits first.
    retry: Option<(usize, usize, Duration)>,
}

/// The elapsed time is shown in steps of this, so the message is not edited
/// every second just to count.
const ELAPSED_STEP: u64 = 10;

impl Status {
    fn render(&self, model: &str, elapsed: Duration) -> String {
        let shown = Duration::from_secs(elapsed.as_secs() / ELAPSED_STEP * ELAPSED_STEP);
        let mut text = match shown.is_zero() {
            true => "⏳ Working on it".to_owned(),
            false => format!("⏳ Working on it ({})", duration(shown)),
        };
        for step in &self.steps {
            text.push_str(&format!("\n• {step}"));
        }
        if let Some((attempt, limit, wait)) = self.retry {
            text.push_str(&format!(
                "\n⚠️ {model} isn't answering. Trying again ({attempt} of {limit}, after {})",
                duration(wait)
            ));
        }
        text
    }
}

async fn show(
    transport: Arc<dyn Transport>,
    chat: String,
    model: String,
    pace: Pace,
    mut updates: mpsc::UnboundedReceiver<Update>,
) {
    let started = Instant::now();
    let mut status = Status::default();
    // The status message, once posted; `None` inside when the service
    // cannot edit messages, so it is not posted again.
    let mut posted: Option<Option<String>> = None;
    let mut shown = String::new();
    let mut last_edit: Option<Instant> = None;
    let mut last_typing: Option<Instant> = None;
    let mut tick = tokio::time::interval(Duration::from_millis(250));
    loop {
        tokio::select! {
            update = updates.recv() => match update {
                Some(Update::Step(step)) => {
                    status.steps.push(step);
                    if status.steps.len() > MAX_STEPS {
                        status.steps.remove(0);
                    }
                    // A step means the model answered: any retry is over.
                    status.retry = None;
                }
                Some(Update::Retry { attempt, limit, delay }) => {
                    status.retry = Some((attempt, limit, delay));
                }
                Some(Update::Done) | None => break,
            },
            _ = tick.tick() => {}
        }
        let now = Instant::now();
        // Only a nicety: a failure is not worth a log line each time.
        if last_typing.is_none_or(|at| now.duration_since(at) >= pace.typing_every) {
            let _ = transport.typing(&chat).await;
            last_typing = Some(now);
        }
        let elapsed = now.duration_since(started);
        let worth_showing =
            !status.steps.is_empty() || status.retry.is_some() || elapsed >= pace.show_after;
        if !worth_showing || last_edit.is_some_and(|at| now.duration_since(at) < pace.edit_every) {
            continue;
        }
        let text = status.render(&model, elapsed);
        if text == shown {
            continue;
        }
        match &posted {
            None => match transport.post(&chat, &text).await {
                Ok(id) => posted = Some(id),
                Err(error) => {
                    eprintln!("gateway: cannot post a status message: {error:#}");
                    posted = Some(None);
                }
            },
            Some(Some(id)) => {
                if let Err(error) = transport.edit(&chat, id, &text).await {
                    eprintln!("gateway: cannot update the status message: {error:#}");
                }
            }
            Some(None) => {}
        }
        shown = text;
        last_edit = Some(now);
    }
    if let Some(Some(id)) = posted
        && let Err(error) = transport.delete(&chat, &id).await
    {
        eprintln!("gateway: cannot remove the status message: {error:#}");
        let _ = transport.edit(&chat, &id, "✓ Done").await;
    }
}

/// `elapsed` as people say it: "5s", "1m 12s".
fn duration(elapsed: Duration) -> String {
    let seconds = elapsed.as_secs();
    match seconds {
        0..60 => format!("{seconds}s"),
        _ => format!("{}m {}s", seconds / 60, seconds % 60),
    }
}

/// One line saying what a tool call does, without anything that could be a
/// secret.
pub fn describe(call: &ToolCall) -> String {
    let text = |key: &str| call.arguments.get(key).and_then(|value| value.as_str());
    let shared = text("scope") == Some("shared");
    let path = text("path").unwrap_or("MEMORY.md");
    match call.name.as_str() {
        "run_shell" => match text("command") {
            Some(command) => format!("running `{}`", shown_command(command)),
            None => "running a command".into(),
        },
        "skill_read" => match (text("name"), text("path")) {
            (Some(name), Some(path)) if path != "SKILL.md" => {
                format!("reading {path} of skill {name}")
            }
            (Some(name), _) => format!("reading skill {name}"),
            _ => "reading a skill".into(),
        },
        "memory_read" => format!(
            "reading {}memory {path}",
            if shared { "shared " } else { "" }
        ),
        "memory_list" => format!("listing {}memory", if shared { "shared " } else { "" }),
        "memory_write" => format!(
            "saving to {}memory {path}",
            if shared { "shared " } else { "" }
        ),
        "web_search" => match text("query") {
            Some(query) => format!("searching the web for “{}”", clip(query, 60)),
            None => "searching the web".into(),
        },
        "delegate_task" => "handing a task to a subagent".into(),
        "chat_send_file" => match text("path") {
            Some(path) => format!(
                "sending {}",
                clip(path.rsplit('/').next().unwrap_or(path), 60)
            ),
            None => "sending a file".into(),
        },
        "schedule_add" => "setting up a scheduled task".into(),
        "schedule_list" => "listing scheduled tasks".into(),
        "schedule_remove" => "removing a scheduled task".into(),
        "session_status" => "checking which model it is on".into(),
        other => format!("using {other}"),
    }
}

/// A command shortened for display, with anything that looks like a token
/// or password hidden.
fn shown_command(command: &str) -> String {
    let first_line = command.lines().next().unwrap_or_default();
    let masked: Vec<String> = first_line
        .split(' ')
        .map(|word| {
            let secretish = word.len() >= 20
                && !word.contains('/')
                && word.chars().any(|c| c.is_ascii_digit())
                && word.chars().any(|c| c.is_ascii_alphabetic());
            if secretish {
                "…".to_owned()
            } else {
                word.to_owned()
            }
        })
        .collect();
    let mut shown = clip(&masked.join(" "), MAX_COMMAND_CHARS);
    if command.lines().count() > 1 && !shown.ends_with('…') {
        shown.push_str(" …");
    }
    // A backtick would end the code span early.
    shown.replace('`', "'")
}

fn clip(text: &str, chars: usize) -> String {
    if text.chars().count() <= chars {
        text.to_owned()
    } else {
        let mut clipped: String = text.chars().take(chars).collect();
        clipped.push('…');
        clipped
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gateway::{Inbound, Service};
    use anyhow::Result;
    use async_trait::async_trait;
    use serde_json::json;
    use std::sync::Mutex;

    fn call(name: &str, arguments: serde_json::Value) -> ToolCall {
        ToolCall {
            id: "c".into(),
            name: name.into(),
            arguments,
        }
    }

    #[test]
    fn tool_calls_read_as_plain_steps_without_secrets() {
        assert_eq!(
            describe(&call("skill_read", json!({"name": "fastener-holes"}))),
            "reading skill fastener-holes"
        );
        assert_eq!(
            describe(&call(
                "memory_write",
                json!({"scope": "shared", "path": "sops/x.md", "content": "…"})
            )),
            "saving to shared memory sops/x.md"
        );
        let shell = describe(&call(
            "run_shell",
            json!({"command": "curl -H 'Authorization: Bearer 46db76e67ceff879e05d1663' https://example.com/api/v1/repos"}),
        ));
        assert!(!shell.contains("46db76e6"), "{shell}");
        assert!(
            shell.starts_with("running `curl -H 'Authorization: Bearer … https://"),
            "{shell}"
        );
        assert!(shell.chars().count() < 80, "{shell}");
        let multi = describe(&call("run_shell", json!({"command": "cd ~/x\nmake test"})));
        assert_eq!(multi, "running `cd ~/x …`");
        assert_eq!(describe(&call("view_image", json!({}))), "using view_image");
    }

    #[test]
    fn a_retry_says_the_model_is_not_answering_and_when_it_tries_again() {
        let status = Status {
            steps: vec!["reading skill yapcad".into()],
            retry: Some((3, 24, Duration::from_secs(18))),
        };
        assert_eq!(
            status.render("cyberfrost", Duration::from_secs(78)),
            "⏳ Working on it (1m 10s)\n• reading skill yapcad\n⚠️ cyberfrost isn't answering. \
             Trying again (3 of 24, after 18s)"
        );
        assert_eq!(
            Status::default().render("opus", Duration::from_secs(9)),
            "⏳ Working on it"
        );
    }

    /// A chat that records what was posted, edited and deleted.
    #[derive(Default)]
    struct Recorder {
        log: Mutex<Vec<String>>,
    }

    #[async_trait]
    impl Transport for Recorder {
        fn service(&self) -> Service {
            Service::Mattermost
        }
        async fn receive(&self) -> Result<Vec<Inbound>> {
            std::future::pending().await
        }
        async fn send(&self, _chat: &str, text: &str) -> Result<()> {
            self.log.lock().unwrap().push(format!("send {text}"));
            Ok(())
        }
        async fn typing(&self, _chat: &str) -> Result<()> {
            self.log.lock().unwrap().push("typing".into());
            Ok(())
        }
        async fn post(&self, _chat: &str, text: &str) -> Result<Option<String>> {
            self.log.lock().unwrap().push(format!("post {text}"));
            Ok(Some("p1".into()))
        }
        async fn edit(&self, _chat: &str, id: &str, text: &str) -> Result<()> {
            self.log.lock().unwrap().push(format!("edit {id} {text}"));
            Ok(())
        }
        async fn delete(&self, _chat: &str, id: &str) -> Result<()> {
            self.log.lock().unwrap().push(format!("delete {id}"));
            Ok(())
        }
    }

    fn quick() -> Pace {
        Pace {
            typing_every: Duration::from_millis(100),
            show_after: Duration::from_secs(3600),
            edit_every: Duration::ZERO,
        }
    }

    #[test]
    fn steps_appear_in_one_status_message_that_is_removed_before_the_answer() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let chat = Arc::new(Recorder::default());
        let progress = Progress::start(
            runtime.handle(),
            Arc::clone(&chat) as Arc<dyn Transport>,
            "c1".into(),
            "opus".into(),
            quick(),
        );
        std::thread::sleep(Duration::from_millis(350));
        progress.tool(&call("skill_read", json!({"name": "yapcad"})));
        std::thread::sleep(Duration::from_millis(400));
        progress.tool(&call("run_shell", json!({"command": "ls"})));
        std::thread::sleep(Duration::from_millis(400));
        progress.finish();
        let log = chat.log.lock().unwrap().clone();
        let typing = log.iter().filter(|line| *line == "typing").count();
        assert!(typing >= 3, "the indicator is renewed: {log:?}");
        let shown: Vec<&String> = log.iter().filter(|line| *line != "typing").collect();
        assert_eq!(shown.len(), 3, "{log:?}");
        assert!(shown[0].starts_with("post ⏳ Working on it\n"), "{log:?}");
        assert!(shown[0].ends_with("• reading skill yapcad"), "{log:?}");
        assert!(shown[1].starts_with("edit p1 ⏳"), "{log:?}");
        assert!(
            shown[1].ends_with("• reading skill yapcad\n• running `ls`"),
            "{log:?}"
        );
        assert_eq!(shown[2], "delete p1");
    }

    #[test]
    fn a_quick_answer_gets_only_the_typing_indicator() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let chat = Arc::new(Recorder::default());
        let progress = Progress::start(
            runtime.handle(),
            Arc::clone(&chat) as Arc<dyn Transport>,
            "c1".into(),
            "opus".into(),
            quick(),
        );
        std::thread::sleep(Duration::from_millis(250));
        progress.finish();
        let log = chat.log.lock().unwrap().clone();
        assert!(log.iter().all(|line| line == "typing"), "{log:?}");
        assert!(!log.is_empty());
    }
}
