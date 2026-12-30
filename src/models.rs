//! Which model each user's conversation is on, and what it last did.
//!
//! A user may switch between the models their configuration approves
//! (`!model NAME`), and the choice is kept across restarts in the state
//! directory. A switch keeps the conversation: the session is rebound to the
//! other model with its history.
//!
//! What each user's conversation last did (which model answered, whether a
//! fallback did, how big the history is) is recorded here by the gateway and
//! read back two ways: as JSON by the `session_status` tool, which lets the
//! agent answer "which model are you?", and as text by `!status`.

use crate::config::{Config, Model};
use crate::directory::Directory;
use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use serde::Serialize;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};
use xshell_core::{ChatMessage, ToolDefinition};
use xshell_execution::{
    ProvidedTool, TokenMeasure, ToolAccess, ToolApproval, ToolContext, ToolProvider,
};

/// The tool every session has.
pub const TOOL_NAMES: [&str; 1] = ["session_status"];

/// The file in the state directory that keeps users' choices.
const CHOICES_FILE: &str = "model-choices.json";

/// What one user's conversation last did.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Activity {
    /// The model that wrote the last answer.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub answered_by: Option<String>,
    /// The model that failed, when the last answer came from its fallback.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fell_back_from: Option<String>,
    /// The history after the last turn, as xshell measures it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub history: Option<HistorySize>,
    /// Tokens the provider reported for the last turn, summed over the
    /// turn's requests: a turn that used tools sent the history more than
    /// once.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_turn_tokens: Option<TokenMeasure>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct HistorySize {
    pub messages: usize,
    pub bytes: usize,
    /// xshell's estimate of the bytes in tokens.
    pub estimated_tokens: usize,
}

impl HistorySize {
    pub fn of(history: &[ChatMessage]) -> Self {
        Self {
            messages: history.len(),
            bytes: xshell_execution::history_bytes(history),
            estimated_tokens: xshell_execution::estimate_history_tokens(history),
        }
    }
}

pub struct Models {
    config: Arc<Config>,
    /// Where choices are kept; `None` keeps them in memory only.
    path: Option<PathBuf>,
    choices: Mutex<BTreeMap<String, String>>,
    activity: Mutex<HashMap<String, Activity>>,
}

impl Models {
    /// Users' choices from the state directory. A file that cannot be read
    /// is reported and ignored: everyone starts on their first model.
    pub fn load(config: Arc<Config>) -> Self {
        let path = config.state_directory.join(CHOICES_FILE);
        let choices = match std::fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_else(|error| {
                eprintln!(
                    "gateway: ignoring {}, which is not valid: {error}",
                    path.display()
                );
                BTreeMap::new()
            }),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => BTreeMap::new(),
            Err(error) => {
                eprintln!("gateway: cannot read {}: {error}", path.display());
                BTreeMap::new()
            }
        };
        Self {
            config,
            path: Some(path),
            choices: Mutex::new(choices),
            activity: Mutex::new(HashMap::new()),
        }
    }

    /// Choices kept in memory only, for tests.
    pub fn in_memory(config: Arc<Config>) -> Self {
        Self {
            config,
            path: None,
            choices: Mutex::new(BTreeMap::new()),
            activity: Mutex::new(HashMap::new()),
        }
    }

    /// The model `user`'s conversation should be on: their choice, or the
    /// first on their list. The second value is a choice that is no longer
    /// on their list, which this forgets; the user should be told.
    pub fn resolve(&self, user: &str) -> (String, Option<String>) {
        let allowed = self.config.models_for(user);
        let first = allowed[0].clone();
        let mut choices = lock(&self.choices);
        match choices.get(user) {
            Some(choice) if allowed.contains(choice) => (choice.clone(), None),
            Some(_) => {
                let stale = choices.remove(user);
                if let Err(error) = self.save(&choices) {
                    eprintln!("gateway: cannot forget {user}'s model choice: {error:#}");
                }
                (first, stale)
            }
            None => (first, None),
        }
    }

    /// Put `user` on `name`, one of their models, from now on.
    pub fn choose(&self, user: &str, name: &str) -> Result<()> {
        if !self
            .config
            .models_for(user)
            .iter()
            .any(|model| model == name)
        {
            bail!("{name:?} is not one of {user}'s models");
        }
        let mut choices = lock(&self.choices);
        choices.insert(user.to_owned(), name.to_owned());
        self.save(&choices)
    }

    fn save(&self, choices: &BTreeMap<String, String>) -> Result<()> {
        let Some(path) = &self.path else {
            return Ok(());
        };
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("cannot create {}", parent.display()))?;
        }
        // Written aside and renamed, so a crash leaves the old file or the
        // new one, never half of one.
        let temporary = path.with_extension("json.new");
        std::fs::write(&temporary, serde_json::to_vec_pretty(choices)?)
            .with_context(|| format!("cannot write {}", temporary.display()))?;
        std::fs::rename(&temporary, path)
            .with_context(|| format!("cannot replace {}", path.display()))
    }

    pub fn model(&self, name: &str) -> Option<&Model> {
        self.config.model_named(name)
    }

    /// Change what `user`'s conversation last did.
    pub fn record(&self, user: &str, change: impl FnOnce(&mut Activity)) {
        change(lock(&self.activity).entry(user.to_owned()).or_default());
    }

    pub fn activity(&self, user: &str) -> Activity {
        lock(&self.activity).get(user).cloned().unwrap_or_default()
    }

    /// The `session_status` tool's answer for `user`.
    pub fn report(&self, user: &str) -> Value {
        let current = self.current(user);
        let describe = |name: &str| {
            let model = self.model(name);
            json!({
                "name": name,
                "provider": model.map(|model| model.provider.as_str()),
                "model": model.map(|model| model.model.as_str()),
                "context_tokens": model.and_then(|model| model.context_tokens),
                "fallback": model.and_then(|model| model.fallback.as_deref()),
                "subagent_model": model.and_then(|model| model.subagent_model.as_deref()),
                "tool_model": model.and_then(|model| model.tool_model.as_deref()),
            })
        };
        let activity = self.activity(user);
        let mut report = json!({
            "current_model": describe(&current),
            "available_models": self.config.models_for(user).iter()
                .map(|name| describe(name)).collect::<Vec<_>>(),
            "how_to_switch": "Only the user can switch, by sending !model NAME.",
            // The skills the configuration gives this user. The system
            // prompt's "Skills" section lists those installed and usable now;
            // read one with skill_read.
            "skills": self.config.skills_for(user),
            "last_turn": activity,
        });
        match self.fullness(user, &current) {
            Some(Fullness::Measured { percent, .. }) => {
                report["context_used_percent"] = json!(percent);
            }
            Some(Fullness::Estimated { percent }) => {
                report["context_used_percent_estimate"] = json!(percent);
            }
            None => {}
        }
        report
    }

    /// `!status`: the same, for a person to read.
    pub fn describe(&self, user: &str) -> String {
        let current = self.current(user);
        let mut lines = vec![format!("Model: {}", self.label(&current))];
        let others: Vec<String> = self
            .config
            .models_for(user)
            .into_iter()
            .filter(|name| *name != current)
            .collect();
        if !others.is_empty() {
            lines.push(format!(
                "Also available: {} (switch with !model NAME)",
                others.join(", ")
            ));
        }
        if let Some(fallback) = self
            .model(&current)
            .and_then(|model| model.fallback.as_deref())
        {
            lines.push(format!("If {current} fails, {fallback} answers instead."));
        }
        if let Some(model) = self.model(&current) {
            match (&model.subagent_model, &model.tool_model) {
                (Some(reader), Some(actor)) if reader == actor => {
                    lines.push(format!("Subagents: {reader}"));
                }
                (Some(reader), Some(actor)) => lines.push(format!(
                    "Subagents: {reader}, or {actor} for those that use tools"
                )),
                (Some(reader), None) => lines.push(format!("Subagents: {reader}")),
                (None, Some(actor)) => lines.push(format!(
                    "Subagents: {current}, or {actor} for those that use tools"
                )),
                (None, None) => {}
            }
        }
        let activity = self.activity(user);
        if let Some(history) = activity.history {
            let context = self.model(&current).and_then(|model| model.context_tokens);
            let line = match (self.fullness(user, &current), context) {
                (Some(Fullness::Measured { tokens, percent }), Some(context)) => format!(
                    "Conversation: {} messages; the last request was {} tokens, {percent}% of \
{current}'s {}",
                    history.messages,
                    thousands(tokens),
                    thousands(context)
                ),
                (Some(Fullness::Estimated { percent }), Some(context)) => format!(
                    "Conversation: {} messages, about {} tokens of {current}'s {} ({percent}%)",
                    history.messages,
                    thousands(history.estimated_tokens),
                    thousands(context)
                ),
                _ => format!(
                    "Conversation: {} messages, about {} tokens",
                    history.messages,
                    thousands(history.estimated_tokens)
                ),
            };
            lines.push(line);
        }
        match (&activity.answered_by, &activity.fell_back_from) {
            (Some(by), Some(from)) => lines.push(format!(
                "Last answer: from {by}, because {from} was unavailable"
            )),
            (Some(by), None) if *by != current => {
                lines.push(format!("Last answer: from {by}"));
            }
            _ => {}
        }
        lines.join("\n")
    }

    /// `name` and what it is, for a person.
    pub fn label(&self, name: &str) -> String {
        match self.model(name) {
            Some(model) => format!("{name} ({})", model.model),
            None => name.to_owned(),
        }
    }

    /// The model `user` is on, without forgetting a stale choice.
    pub fn current(&self, user: &str) -> String {
        let allowed = self.config.models_for(user);
        match lock(&self.choices).get(user) {
            Some(choice) if allowed.contains(choice) => choice.clone(),
            _ => allowed[0].clone(),
        }
    }

    /// How much of `model`'s context window the conversation takes, when
    /// the model's window is configured. The provider's count of the last
    /// request is used when `model` made it; after a switch or a fallback
    /// that count is another model's, in another model's tokens, so the
    /// history is estimated instead.
    fn fullness(&self, user: &str, model: &str) -> Option<Fullness> {
        let context = self
            .model(model)?
            .context_tokens
            .filter(|&tokens| tokens > 0)?;
        let activity = self.activity(user);
        let measured = activity
            .last_turn_tokens
            .and_then(|tokens| tokens.last_prompt)
            .filter(|_| activity.answered_by.as_deref() == Some(model));
        match measured {
            Some(tokens) => {
                let tokens = usize::try_from(tokens).unwrap_or(usize::MAX);
                Some(Fullness::Measured {
                    tokens,
                    percent: tokens.saturating_mul(100) / context,
                })
            }
            None => Some(Fullness::Estimated {
                percent: activity.history?.estimated_tokens * 100 / context,
            }),
        }
    }
}

/// How full a model's context window is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Fullness {
    /// From the provider's count of the last request's input.
    Measured { tokens: usize, percent: usize },
    /// From xshell's estimate of the history's size.
    Estimated { percent: usize },
}

/// `12345` as `12,345`.
fn thousands(number: usize) -> String {
    let digits = number.to_string();
    let mut out = String::new();
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            out.push(',');
        }
        out.push(digit);
    }
    out
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// The `session_status` tool. Like the memory tools, it answers for the
/// user the daemon's session id belongs to, never one the model names.
pub struct StatusProvider {
    models: Arc<Models>,
    directory: Arc<Directory>,
}

impl StatusProvider {
    pub fn new(models: Arc<Models>, directory: Arc<Directory>) -> Self {
        Self { models, directory }
    }
}

#[async_trait]
impl ToolProvider for StatusProvider {
    fn name(&self) -> &str {
        "status"
    }

    fn tools(&self) -> Vec<ProvidedTool> {
        vec![ProvidedTool {
            definition: ToolDefinition {
                name: TOOL_NAMES[0].into(),
                description: "Report which model is answering in this conversation, which \
other models the user can switch to, which models subagents run on, whether the last answer \
came from a fallback model, and how much of the context window the conversation uses."
                    .into(),
                parameters: json!({
                    "type": "object",
                    "properties": {},
                    "additionalProperties": false
                }),
            },
            access: ToolAccess::ReadOnly,
            approval: ToolApproval::NotRequired,
        }]
    }

    async fn call(&self, tool: &str, context: ToolContext) -> Result<String> {
        if tool != TOOL_NAMES[0] {
            bail!("unknown tool {tool}");
        }
        let user = context
            .session_id
            .as_deref()
            .and_then(|session| self.directory.user_for(session))
            .context("this session belongs to no user")?;
        Ok(serde_json::to_string_pretty(&self.models.report(&user))?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(state: &std::path::Path, extra: &str) -> Arc<Config> {
        let config: Config = toml::from_str(&format!(
            "workspace = \"/w\"\nstate_directory = \"{}\"\n\
default_models = [\"big\", \"small\"]\n\
[models.big]\nprovider = \"p\"\nmodel = \"big-1\"\nbase_url = \"u\"\n\
context_tokens = 1000\nfallback = \"small\"\n\
[models.small]\nprovider = \"p\"\nmodel = \"small-1\"\nbase_url = \"u\"\n\
[models.solo]\nprovider = \"p\"\nmodel = \"solo-1\"\nbase_url = \"u\"\n\
[[users]]\nname = \"rich\"\n[[users]]\nname = \"pat\"\nmodels = [\"solo\"]\n{extra}",
            state.display()
        ))
        .unwrap();
        config.validate().unwrap();
        Arc::new(config)
    }

    #[test]
    fn a_choice_is_kept_across_restarts_and_forgotten_when_withdrawn() {
        let temporary = tempfile::TempDir::new().unwrap();
        let models = Models::load(config(temporary.path(), ""));
        assert_eq!(models.resolve("rich"), ("big".to_owned(), None));
        assert_eq!(models.resolve("pat"), ("solo".to_owned(), None));
        models.choose("rich", "small").unwrap();
        // Not on pat's list, nor anyone's.
        assert!(models.choose("pat", "big").is_err());
        assert!(models.choose("rich", "huge").is_err());

        let restarted = Models::load(config(temporary.path(), ""));
        assert_eq!(restarted.resolve("rich"), ("small".to_owned(), None));

        // The configuration takes small away from rich: back to the first,
        // and the old choice is reported once.
        let narrowed = Models::load(config(
            temporary.path(),
            "[[users]]\nname = \"sam\"\nmodels = [\"solo\"]\n",
        ));
        narrowed.choose("sam", "solo").unwrap();
        std::fs::write(
            temporary.path().join(CHOICES_FILE),
            r#"{"rich": "gone", "sam": "solo"}"#,
        )
        .unwrap();
        let reloaded = Models::load(config(temporary.path(), ""));
        assert_eq!(
            reloaded.resolve("rich"),
            ("big".to_owned(), Some("gone".to_owned()))
        );
        assert_eq!(reloaded.resolve("rich"), ("big".to_owned(), None));

        // A damaged file is ignored, not fatal.
        std::fs::write(temporary.path().join(CHOICES_FILE), "{").unwrap();
        let damaged = Models::load(config(temporary.path(), ""));
        assert_eq!(damaged.resolve("rich"), ("big".to_owned(), None));
    }

    #[test]
    fn the_status_names_the_user_s_skills() {
        let models = Models::in_memory(config(
            std::path::Path::new("/s"),
            "[[users]]\nname = \"lee\"\nskills = [\"yapcad\", \"voron\"]\n",
        ));
        assert_eq!(models.report("lee")["skills"], json!(["yapcad", "voron"]));
        assert_eq!(models.report("rich")["skills"], json!([]));
    }

    #[test]
    fn the_status_says_which_model_answered_and_how_full_the_context_is() {
        let models = Models::in_memory(config(std::path::Path::new("/s"), ""));
        models.record("rich", |activity| {
            activity.answered_by = Some("small".into());
            activity.fell_back_from = Some("big".into());
            activity.history = Some(HistorySize {
                messages: 4,
                bytes: 1200,
                estimated_tokens: 400,
            });
        });
        let report = models.report("rich");
        assert_eq!(report["current_model"]["name"], "big");
        assert_eq!(report["current_model"]["fallback"], "small");
        assert_eq!(report["available_models"].as_array().unwrap().len(), 2);
        assert_eq!(report["last_turn"]["fell_back_from"], "big");
        assert_eq!(report["context_used_percent_estimate"], 40);
        let text = models.describe("rich");
        assert_eq!(
            text,
            "Model: big (big-1)\n\
Also available: small (switch with !model NAME)\n\
If big fails, small answers instead.\n\
Conversation: 4 messages, about 400 tokens of big's 1,000 (40%)\n\
Last answer: from small, because big was unavailable"
        );
        // The provider's count of the last request, once the model on now
        // has made one.
        models.record("rich", |activity| {
            activity.answered_by = Some("big".into());
            activity.fell_back_from = None;
            activity.last_turn_tokens = Some(TokenMeasure {
                last_prompt: Some(612),
                ..TokenMeasure::default()
            });
        });
        let report = models.report("rich");
        assert_eq!(report["context_used_percent"], 61);
        assert!(report.get("context_used_percent_estimate").is_none());
        assert!(
            models.describe("rich").contains(
                "Conversation: 4 messages; the last request was 612 tokens, 61% of big's 1,000"
            ),
            "{}",
            models.describe("rich")
        );
        // A count from another model is in that model's tokens: estimated.
        models.record("rich", |activity| {
            activity.answered_by = Some("small".into());
        });
        assert_eq!(models.report("rich")["context_used_percent_estimate"], 40);
        // Another user's activity is their own.
        assert_eq!(models.describe("pat"), "Model: solo (solo-1)");
        assert_eq!(thousands(1_234_567), "1,234,567");
        assert_eq!(thousands(999), "999");
    }
}
