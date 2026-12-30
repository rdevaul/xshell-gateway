//! The gateway's configuration file.

use crate::gateway::Service;
use anyhow::{Context, Result, bail};
use serde::Deserialize;
use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use xshell_core::AnthropicSettings;
use xshell_session::{ModelBinding, SubagentBindings};

/// Everything the gateway reads from its configuration file.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// The assistant's workspace: `SOUL.md`, `IDENTITY.md`, `AGENTS.md` and
    /// the `memory/` tree (see [`crate::workspace::Workspace`]).
    pub workspace: PathBuf,
    /// Where the embedded session daemon keeps its state and socket.
    pub state_directory: PathBuf,
    /// The xshell configuration file for the embedded daemon: model
    /// profiles, limits, audit. Without it the daemon uses its defaults.
    #[serde(default)]
    pub xshell_config: Option<PathBuf>,
    /// The one model every user's session is bound to, named `default`.
    /// Use `[models.NAME]` instead to offer several.
    #[serde(default)]
    pub model: Option<Model>,
    /// The models users can switch between, by name (see
    /// [`crate::models`]).
    #[serde(default)]
    pub models: BTreeMap<String, Model>,
    /// The models a user without their own `models` list may use; the
    /// first is where their conversation starts. Needed when `[models]`
    /// names more than one.
    #[serde(default)]
    pub default_models: Option<Vec<String>>,
    #[serde(default)]
    pub telegram: Option<Telegram>,
    #[serde(default)]
    pub mattermost: Option<Mattermost>,
    /// Web search for the `web` tool group; absent means no web tools.
    #[serde(default)]
    pub web_search: Option<WebSearch>,
    /// Periodic check-ins; absent means none.
    #[serde(default)]
    pub heartbeat: Option<Heartbeat>,
    #[serde(default, rename = "users")]
    pub users: Vec<User>,
}

/// Which search service `web_search` uses (see [`crate::web`]).
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WebSearch {
    /// `searxng` or `brave`.
    pub backend: String,
    /// The SearXNG instance's address.
    #[serde(default)]
    pub url: Option<String>,
    /// The name of the environment variable holding the Brave API key.
    #[serde(default)]
    pub api_key_env: Option<String>,
}

/// The tool groups a user can be given, and the tools in each.
pub const TOOL_GROUPS: [(&str, &[&str]); 5] = [
    ("memory", &crate::memory::TOOL_NAMES),
    ("media", &crate::media::TOOL_NAMES),
    ("schedule", &crate::schedule::TOOL_NAMES),
    ("web", &crate::web::TOOL_NAMES),
    // xshell's own delegation tool; see `Model::subagent_model`.
    ("subagents", &[DELEGATE_TOOL]),
];

/// xshell's tool for handing a task to a subagent.
const DELEGATE_TOOL: &str = "delegate_task";

/// xshell's own shell tool, given by a user's `shell` setting.
const SHELL_TOOL: &str = "run_shell";

/// Whether a user's agent may run shell commands, and how they are held in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Shell {
    /// Any command, without asking, as the account `sybild` runs under.
    /// Nothing confines it to this user's data. What it does is still
    /// subject to the xshell configuration: its approval policy can deny
    /// commands, and its audit log records every one.
    Unrestricted,
}

/// When heartbeats run (see [`crate::heartbeat`]).
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Heartbeat {
    /// Minutes between one user's heartbeats; at least 5.
    pub every_minutes: u32,
    /// Local hours heartbeats may run in, as `HH:MM-HH:MM`; any time when
    /// absent.
    #[serde(default)]
    pub active_hours: Option<String>,
}

impl Heartbeat {
    pub fn active_hours(&self) -> Result<Option<crate::heartbeat::ActiveHours>> {
        self.active_hours
            .as_deref()
            .map(crate::heartbeat::ActiveHours::parse)
            .transpose()
    }
}

/// A model binding. When it names `api_key_env`, the embedded daemon accepts
/// it only if `xshell_config` has a `[models.NAME]` profile with the same
/// provider, base URL and variable.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Model {
    #[serde(default)]
    pub profile_name: Option<String>,
    pub provider: String,
    pub model: String,
    pub base_url: String,
    #[serde(default)]
    pub api_key_env: Option<String>,
    #[serde(default)]
    pub max_history_bytes: Option<usize>,
    #[serde(default)]
    pub context_tokens: Option<usize>,
    #[serde(default)]
    pub reserve_output_tokens: Option<usize>,
    /// Whether the model takes images. Only then are images sent in chat
    /// passed on to it.
    #[serde(default)]
    pub vision: bool,
    /// How many of the conversation's most recent images each request
    /// carries; earlier ones are sent as placeholders. Some endpoints limit
    /// this. Without it, there is no limit.
    #[serde(default)]
    pub max_images: Option<usize>,
    /// Settings for `provider = "anthropic"` only, as the `[model.anthropic]`
    /// table: effort, thinking, prompt caching and server-side compaction.
    /// The field names are those of an xshell model profile.
    #[serde(default)]
    pub anthropic: AnthropicSettings,
    /// The model that answers instead when this one fails before doing
    /// anything. It must be on the list of every user who has this one.
    #[serde(default)]
    pub fallback: Option<String>,
    /// The model, another `[models.NAME]`, that subagents run on when this
    /// one hands a task off with `delegate_task`. Without it they run on
    /// this model.
    #[serde(default)]
    pub subagent_model: Option<String>,
    /// The model for subagents handed this one's tools (`"tools":
    /// "inherit"`), which can act rather than only read. Without it they
    /// run on `subagent_model`.
    #[serde(default)]
    pub tool_model: Option<String>,
}

impl Model {
    /// Refuse Anthropic settings the provider would reject, here rather than
    /// on every turn, and Anthropic settings on another provider. `section`
    /// is the model's table, such as `[models.claude]`, for messages.
    pub fn validate(&self, section: &str) -> Result<()> {
        let table = format!("{}.anthropic]", section.trim_end_matches(']'));
        if self.provider == "anthropic" {
            xshell_adapters::AnthropicOptions::from_settings(&self.anthropic)
                .map_err(anyhow::Error::msg)
                .with_context(|| format!("invalid {table}"))?;
        } else if !self.anthropic.is_default() {
            bail!(
                "{table} applies only to provider = \"anthropic\", not {:?}",
                self.provider
            );
        }
        Ok(())
    }

    /// Whether this model names models for its subagents.
    pub fn has_subagent_models(&self) -> bool {
        self.subagent_model.is_some() || self.tool_model.is_some()
    }

    /// The binding for this model alone, without its subagent models; see
    /// [`Config::binding`].
    pub fn binding(&self) -> ModelBinding {
        ModelBinding {
            profile_name: self.profile_name.clone(),
            provider: self.provider.clone(),
            model: self.model.clone(),
            base_url: self.base_url.clone(),
            api_key_env: self.api_key_env.clone(),
            max_history_bytes: self.max_history_bytes,
            context_tokens: self.context_tokens,
            reserve_output_tokens: self.reserve_output_tokens,
            vision: self.vision,
            max_images: self.max_images,
            anthropic: self.anthropic.clone(),
            // The gateway has no `[models.NAME.openai]` table yet, so an
            // OpenAI-style model uses Chat Completions with no reasoning
            // effort, as before xshell had these settings.
            openai: Default::default(),
            // A credential command is named by the daemon's own profile,
            // never by the gateway.
            api_key_command: false,
            subagents: None,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Telegram {
    /// The name of the environment variable holding the bot token. The
    /// token itself never goes in this file.
    pub token_env: String,
}

/// A Mattermost server, reached as a bot account (see
/// [`crate::mattermost`]).
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Mattermost {
    /// The server's address, such as `https://chat.example.com`.
    pub url: String,
    /// The name of the environment variable holding the bot's access
    /// token. The token itself never goes in this file.
    pub token_env: String,
    /// A PEM file of certificate authorities to trust for this server, in
    /// addition to the system's.
    #[serde(default)]
    pub ca_file: Option<PathBuf>,
}

/// One person the assistant talks to.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct User {
    /// Names the user's memory directory and session, so it is restricted
    /// to a-z, 0-9, `_` and `-`, starting with a letter.
    pub name: String,
    /// The user's Telegram account. Messages from any other account are
    /// refused.
    #[serde(default)]
    pub telegram_id: Option<i64>,
    /// The user's Mattermost username, without the `@`.
    #[serde(default)]
    pub mattermost: Option<String>,
    /// Where heartbeats and scheduled tasks reach a user with accounts on
    /// more than one service: `telegram` or `mattermost`.
    #[serde(default)]
    pub home: Option<Service>,
    /// The tool groups this user's agent has: any of `memory`, `schedule`
    /// and `web`. Without it the user gets `memory` and `schedule`, plus
    /// `web` when `[web_search]` is configured.
    #[serde(default)]
    pub tools: Option<Vec<String>>,
    /// Shell access; none when absent.
    #[serde(default)]
    pub shell: Option<Shell>,
    /// The models this user may switch between, replacing `default_models`;
    /// the first is where their conversation starts.
    #[serde(default)]
    pub models: Option<Vec<String>>,
    /// The signed skills this user's agent may use, by name. Each must be
    /// installed in the session daemon (`xshell skills install`), with
    /// skills turned on in `xshell_config`. None when absent.
    #[serde(default)]
    pub skills: Option<Vec<String>>,
    /// `"write"` lets this user's agent change the shared memory, which
    /// every user's conversations see. Absent or `"read"`: it can only read
    /// it.
    #[serde(default)]
    pub shared_memory: Option<SharedMemory>,
}

/// What a user's agent may do with the shared memory.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SharedMemory {
    Read,
    Write,
}

/// Most skills one user may have: the session daemon's limit.
pub const MAX_USER_SKILLS: usize = 64;

/// The name `[model]` is known by.
pub const DEFAULT_MODEL_NAME: &str = "default";

impl Config {
    pub fn load(path: &Path) -> Result<Self> {
        let source = std::fs::read_to_string(path)
            .with_context(|| format!("cannot read configuration {}", path.display()))?;
        let config: Self = toml::from_str(&source)
            .with_context(|| format!("invalid configuration {}", path.display()))?;
        config.validate()?;
        Ok(config)
    }

    pub fn validate(&self) -> Result<()> {
        self.validate_models()?;
        for (name, path) in [
            ("workspace", &self.workspace),
            ("state_directory", &self.state_directory),
        ] {
            if !path.is_absolute() {
                bail!("{name} must be an absolute path, not {}", path.display());
            }
        }
        if let Some(heartbeat) = &self.heartbeat {
            if heartbeat.every_minutes < 5 {
                bail!("heartbeat.every_minutes must be at least 5");
            }
            heartbeat.active_hours()?;
        }
        if let Some(mattermost) = &self.mattermost {
            let url = reqwest::Url::parse(&mattermost.url)
                .with_context(|| format!("mattermost.url {:?} is not a URL", mattermost.url))?;
            if !matches!(url.scheme(), "https" | "http") {
                bail!("mattermost.url must start with https://");
            }
        }
        if let Some(search) = &self.web_search {
            match search.backend.as_str() {
                "searxng" if search.url.is_none() => {
                    bail!("web_search.url is required for the searxng backend")
                }
                "brave" if search.api_key_env.is_none() => {
                    bail!("web_search.api_key_env is required for the brave backend")
                }
                "searxng" | "brave" => {}
                other => {
                    bail!("unknown web_search.backend {other:?}; use \"searxng\" or \"brave\"")
                }
            }
        }
        for user in &self.users {
            let mut seen = HashSet::new();
            for group in user.tools.iter().flatten() {
                if !TOOL_GROUPS.iter().any(|(name, _)| name == group) {
                    bail!(
                        "user {:?} has unknown tool group {group:?}; the groups are memory, \
media, schedule, web and subagents{}",
                        user.name,
                        if group == "shell" {
                            " (shell access is the separate `shell` setting)"
                        } else {
                            ""
                        }
                    );
                }
                if !seen.insert(group.as_str()) {
                    bail!("user {:?} lists tool group {group:?} twice", user.name);
                }
                if group == "web" && self.web_search.is_none() {
                    bail!(
                        "user {:?} has the web tool group, but there is no [web_search] section",
                        user.name
                    );
                }
            }
        }
        for user in &self.users {
            let skills = user.skills.as_deref().unwrap_or_default();
            if skills.len() > MAX_USER_SKILLS {
                bail!(
                    "user {:?} has {} skills; at most {MAX_USER_SKILLS} are allowed",
                    user.name,
                    skills.len()
                );
            }
            let mut seen = HashSet::new();
            for skill in skills {
                validate_skill_name(skill)
                    .with_context(|| format!("user {:?} has a bad skill name", user.name))?;
                if !seen.insert(skill.as_str()) {
                    bail!("user {:?} lists skill {skill:?} twice", user.name);
                }
            }
        }
        let mut names = HashSet::new();
        let mut accounts = HashSet::new();
        for user in &self.users {
            validate_user_name(&user.name)?;
            if !names.insert(user.name.as_str()) {
                bail!("user {:?} is listed twice", user.name);
            }
            if let Some(username) = &user.mattermost {
                validate_mattermost_username(username)?;
            }
            for (service, account) in user.accounts() {
                if !accounts.insert((service, account.clone())) {
                    bail!("{service} account {account} belongs to more than one user");
                }
            }
            match user.home {
                Some(home) if user.account(home).is_none() => bail!(
                    "user {:?} has home = \"{}\" but no {home} account",
                    user.name,
                    home.to_string().to_lowercase()
                ),
                None if user.accounts().len() > 1 => bail!(
                    "user {:?} has accounts on more than one service, so needs `home` to say \
which one heartbeats and scheduled tasks go to",
                    user.name
                ),
                _ => {}
            }
        }
        Ok(())
    }

    fn validate_models(&self) -> Result<()> {
        match (&self.model, self.models.is_empty()) {
            (Some(_), false) => bail!("use either [model] or [models.NAME], not both"),
            (None, true) => bail!("there is no model: add a [model] or [models.NAME] section"),
            (Some(_), true) if self.default_models.is_some() => {
                bail!("default_models needs [models.NAME] sections; [model] is the only model")
            }
            (None, false) if self.default_models.is_none() && self.models.len() > 1 => bail!(
                "there are several [models.NAME], so default_models must say which ones users \
get, the first being where they start"
            ),
            _ => {}
        }
        if let Some(model) = &self.model {
            model.validate("[model]")?;
        }
        for (name, model) in &self.models {
            validate_model_name(name)?;
            model.validate(&format!("[models.{name}]"))?;
            if let Some(fallback) = &model.fallback {
                if fallback == name {
                    bail!("[models.{name}] falls back to itself");
                }
                if !self.models.contains_key(fallback) {
                    bail!("[models.{name}] falls back to {fallback:?}, which is not a model");
                }
            }
        }
        let sections = self
            .model
            .iter()
            .map(|model| ("[model]".to_owned(), model))
            .chain(
                self.models
                    .iter()
                    .map(|(name, model)| (format!("[models.{name}]"), model)),
            );
        for (section, model) in sections {
            for (key, role) in [
                ("subagent_model", &model.subagent_model),
                ("tool_model", &model.tool_model),
            ] {
                if let Some(role) = role
                    && self.model_named(role).is_none()
                {
                    bail!(
                        "{section} has {key} = {role:?}, which is not a model{}",
                        match self.model {
                            Some(_) => "; name subagent models in [models.NAME] sections",
                            None => "",
                        }
                    );
                }
            }
        }
        if self
            .model
            .as_ref()
            .is_some_and(|model| model.fallback.is_some())
        {
            bail!("[model] is the only model, so it has nothing to fall back to");
        }
        let check = |whose: &str, list: &[String]| -> Result<()> {
            if list.is_empty() {
                bail!("{whose} lists no models");
            }
            let mut seen = HashSet::new();
            for name in list {
                let Some(model) = self.model_named(name) else {
                    bail!("{whose} lists {name:?}, which is not a model");
                };
                if !seen.insert(name.as_str()) {
                    bail!("{whose} lists model {name:?} twice");
                }
                if let Some(fallback) = &model.fallback
                    && !list.contains(fallback)
                {
                    bail!(
                        "{whose} has {name:?}, which falls back to {fallback:?}, so must have \
{fallback:?} too"
                    );
                }
            }
            Ok(())
        };
        if let Some(list) = &self.default_models {
            check("default_models", list)?;
        }
        for user in &self.users {
            if let Some(list) = &user.models {
                check(&format!("user {:?}", user.name), list)?;
            }
        }
        Ok(())
    }

    /// The binding for the model called `name`, with the models it names
    /// for its subagents. Those go as bindings of their own: a subagent
    /// does not delegate, so their own subagent models do not apply.
    pub fn binding(&self, name: &str) -> Option<ModelBinding> {
        let model = self.model_named(name)?;
        let mut binding = model.binding();
        let role = |name: &Option<String>| {
            name.as_deref()
                .and_then(|name| self.model_named(name))
                .map(Model::binding)
        };
        if model.has_subagent_models() {
            binding.subagents = Some(Box::new(SubagentBindings {
                default: role(&model.subagent_model),
                inherit: role(&model.tool_model),
            }));
        }
        Some(binding)
    }

    /// The model called `name`.
    pub fn model_named(&self, name: &str) -> Option<&Model> {
        match &self.model {
            Some(model) => (name == DEFAULT_MODEL_NAME).then_some(model),
            None => self.models.get(name),
        }
    }

    /// The names of the models `user` may use, the one they start on first.
    pub fn models_for(&self, user: &str) -> Vec<String> {
        if self.model.is_some() {
            return vec![DEFAULT_MODEL_NAME.to_owned()];
        }
        if let Some(list) = self.user(user).and_then(|user| user.models.clone()) {
            return list;
        }
        match &self.default_models {
            Some(list) => list.clone(),
            // Validation allows this only with a single model.
            None => self.models.keys().cloned().collect(),
        }
    }

    /// The embedded daemon's socket.
    pub fn socket(&self) -> PathBuf {
        self.state_directory.join("xshelld.sock")
    }

    /// The tool groups `user`'s agent has, in a fixed order.
    pub fn tool_groups(&self, user: &str) -> Vec<&'static str> {
        let chosen = self.user(user).and_then(|user| user.tools.as_ref());
        TOOL_GROUPS
            .iter()
            .map(|(group, _)| *group)
            .filter(|group| match chosen {
                Some(chosen) => chosen.iter().any(|name| name == group),
                None => match *group {
                    "memory" | "media" | "schedule" => true,
                    "web" => self.web_search.is_some(),
                    // Offered when one of the user's models names models
                    // for subagents. The tools are fixed when the session
                    // is created, so not only while on such a model.
                    "subagents" => self.models_for(user).iter().any(|name| {
                        self.model_named(name)
                            .is_some_and(Model::has_subagent_models)
                    }),
                    _ => false,
                },
            })
            .collect()
    }

    /// The names of the tools `user`'s session is limited to.
    pub fn session_tools(&self, user: &str) -> Vec<String> {
        let groups = self.tool_groups(user);
        let mut tools: Vec<String> = TOOL_GROUPS
            .iter()
            .filter(|(group, _)| groups.contains(group))
            .flat_map(|(_, tools)| tools.iter().map(|tool| (*tool).to_owned()))
            .collect();
        // Every session can say which model it is on.
        tools.extend(
            crate::models::TOOL_NAMES
                .iter()
                .map(|tool| (*tool).to_owned()),
        );
        if self.shell(user).is_some() {
            tools.push(SHELL_TOOL.to_owned());
        }
        tools
    }

    /// `user`'s shell access, if they have any.
    pub fn shell(&self, user: &str) -> Option<Shell> {
        self.user(user).and_then(|user| user.shell)
    }

    /// Check that the embedded daemon will let users with an unrestricted
    /// shell run commands unattended. Its approval ceiling is `ask` unless
    /// the xshell configuration raises it; under `ask` every command would
    /// wait for an approval nobody can give from chat and be refused, which
    /// looks like a shell that never works.
    pub fn check_shell_ceiling(&self) -> Result<()> {
        let Some(user) = self.users.iter().find(|user| user.shell.is_some()) else {
            return Ok(());
        };
        let ceiling = match &self.xshell_config {
            Some(path) => {
                let source = std::fs::read_to_string(path)
                    .with_context(|| format!("cannot read xshell_config {}", path.display()))?;
                let parsed: toml::Table = toml::from_str(&source)
                    .with_context(|| format!("invalid xshell_config {}", path.display()))?;
                parsed
                    .get("session_fabric")
                    .and_then(|fabric| fabric.get("max_approval"))
                    .and_then(|value| value.as_str())
                    .map(str::to_owned)
            }
            None => None,
        };
        if ceiling.as_deref() != Some("auto") {
            bail!(
                "user {:?} has shell = \"unrestricted\", which needs the xshell configuration \
(xshell_config) to contain\n\n    [session_fabric]\n    max_approval = \"auto\"\n\n\
so that the session daemon runs their commands without asking",
                user.name
            );
        }
        Ok(())
    }

    /// Whether `user`'s agent may write the shared memory.
    pub fn writes_shared_memory(&self, user: &str) -> bool {
        self.user(user)
            .is_some_and(|user| user.shared_memory == Some(SharedMemory::Write))
    }

    /// The skills `user`'s agent should have, in the order configured.
    pub fn skills_for(&self, user: &str) -> Vec<String> {
        self.user(user)
            .and_then(|user| user.skills.clone())
            .unwrap_or_default()
    }

    /// Check that skills are on in the embedded daemon when any user is
    /// given one. Without `[session_fabric.skills]` in `xshell_config`,
    /// every session would quietly go without its skills.
    pub fn check_skills(&self) -> Result<()> {
        let Some(user) = self.users.iter().find(|user| {
            user.skills
                .as_ref()
                .is_some_and(|skills| !skills.is_empty())
        }) else {
            return Ok(());
        };
        let enabled = match &self.xshell_config {
            Some(path) => {
                let source = std::fs::read_to_string(path)
                    .with_context(|| format!("cannot read xshell_config {}", path.display()))?;
                let parsed: toml::Table = toml::from_str(&source)
                    .with_context(|| format!("invalid xshell_config {}", path.display()))?;
                parsed
                    .get("session_fabric")
                    .and_then(|fabric| fabric.get("skills"))
                    .and_then(|skills| skills.get("enabled"))
                    .and_then(toml::Value::as_bool)
                    .unwrap_or(false)
            }
            None => false,
        };
        if !enabled {
            bail!(
                "user {:?} has skills, which need the xshell configuration (xshell_config) to \
contain\n\n    [session_fabric.skills]\n    enabled = true\n    allowed_signers = \"PATH\"\n\n\
naming who may sign them; install each skill with `xshell skills --socket {} install DIR`",
                user.name,
                self.socket().display()
            );
        }
        Ok(())
    }

    pub fn user(&self, name: &str) -> Option<&User> {
        self.users.iter().find(|user| user.name == name)
    }

    /// The user whose account on `service` is `account`.
    pub fn user_for(&self, service: Service, account: &str) -> Option<&User> {
        self.users
            .iter()
            .find(|user| user.account(service).as_deref() == Some(account))
    }
}

impl User {
    /// The user's account on `service`, as that service's transport names
    /// a message's sender: for Telegram, the numeric id in decimal.
    pub fn account(&self, service: Service) -> Option<String> {
        match service {
            Service::Telegram => self.telegram_id.map(|id| id.to_string()),
            Service::Mattermost => self.mattermost.clone(),
        }
    }

    /// Every account the user has, by service.
    pub fn accounts(&self) -> Vec<(Service, String)> {
        Service::ALL
            .into_iter()
            .filter_map(|service| Some((service, self.account(service)?)))
            .collect()
    }

    /// Where heartbeats and scheduled tasks reach the user: their `home`
    /// service, or their only account.
    pub fn home(&self) -> Option<(Service, String)> {
        match self.home {
            Some(service) => Some((service, self.account(service)?)),
            None => self.accounts().into_iter().next(),
        }
    }
}

/// Mattermost usernames are lower case; the `@` is not part of one.
fn validate_mattermost_username(username: &str) -> Result<()> {
    if let Some(bare) = username.strip_prefix('@') {
        bail!("Mattermost username {username:?} should be written without the @: {bare:?}");
    }
    let valid = !username.is_empty()
        && username.len() <= 64
        && username
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || "._-".contains(c));
    if !valid {
        bail!("Mattermost username {username:?} must be lower-case letters, digits, ., _ and -");
    }
    Ok(())
}

/// A model's name is typed in a chat command.
fn validate_model_name(name: &str) -> Result<()> {
    let mut chars = name.chars();
    let valid = name.len() <= 32
        && chars
            .next()
            .is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || "._-".contains(c));
    if !valid {
        bail!(
            "model name {name:?} must be 1 to 32 characters of a-z, 0-9, ., _ and -, starting \
with a letter or digit"
        );
    }
    Ok(())
}

/// A skill's name, as the signed manifest has it: 1–64 characters of
/// a-z, 0-9, `-` and `_`, starting with a letter.
fn validate_skill_name(name: &str) -> Result<()> {
    let mut bytes = name.bytes();
    let valid = name.len() <= 64
        && bytes.next().is_some_and(|b| b.is_ascii_lowercase())
        && bytes.all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_');
    if !valid {
        bail!(
            "{name:?} is not a skill name: 1-64 characters of a-z, 0-9, '-' and '_', starting \
with a letter"
        );
    }
    Ok(())
}

/// A user name becomes a directory name and part of a session name.
pub fn validate_user_name(name: &str) -> Result<()> {
    let mut chars = name.chars();
    let valid = name.len() <= 32
        && chars.next().is_some_and(|c| c.is_ascii_lowercase())
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-');
    if !valid {
        bail!(
            "user name {name:?} must be 1 to 32 characters of a-z, 0-9, _ and -, starting with \
a letter"
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const EXAMPLE: &str = include_str!("../config.example.toml");

    #[test]
    fn the_example_configuration_is_valid() {
        let config: Config = toml::from_str(EXAMPLE).unwrap();
        config.validate().unwrap();
        assert_eq!(config.users.len(), 2);
        let alice = config.user_for(Service::Telegram, "111111111").unwrap();
        assert_eq!(alice.name, "alice");
        assert_eq!(
            alice.home(),
            Some((Service::Telegram, "111111111".to_owned()))
        );
        assert!(config.user_for(Service::Telegram, "1").is_none());
        assert_eq!(config.socket(), config.state_directory.join("xshelld.sock"));
        assert!(!config.model_named("default").unwrap().binding().vision);
        let heartbeat = config.heartbeat.as_ref().unwrap();
        assert_eq!(heartbeat.every_minutes, 30);
        assert!(heartbeat.active_hours().unwrap().is_some());
    }

    #[test]
    fn users_get_default_tool_groups_unless_they_list_their_own() {
        let config: Config = toml::from_str(EXAMPLE).unwrap();
        // The example configures web search, gives alice a shell, and leaves
        // bob on the defaults.
        assert_eq!(
            config.tool_groups("alice"),
            ["memory", "media", "schedule", "web"]
        );
        assert_eq!(config.shell("alice"), Some(Shell::Unrestricted));
        assert_eq!(config.shell("bob"), None);
        assert!(
            !config
                .session_tools("bob")
                .contains(&"run_shell".to_owned())
        );
        assert_eq!(
            config.tool_groups("bob"),
            ["memory", "media", "schedule", "web"]
        );
        assert_eq!(
            config.session_tools("bob"),
            [
                "memory_read",
                "memory_list",
                "memory_write",
                "chat_send_file",
                "schedule_add",
                "schedule_list",
                "schedule_remove",
                "web_search",
                "session_status"
            ]
        );
        assert_eq!(config.session_tools("alice").last().unwrap(), "run_shell");

        // Without [web_search], the default leaves web out.
        with_users("[[users]]\nname = \"a\"\n").unwrap();
        let plain: Config = toml::from_str(
            "workspace = \"/w\"\nstate_directory = \"/s\"\n[model]\nprovider = \"p\"\n\
model = \"m\"\nbase_url = \"u\"\n[[users]]\nname = \"a\"\n[[users]]\nname = \"b\"\n\
tools = [\"memory\"]\n",
        )
        .unwrap();
        assert_eq!(plain.tool_groups("a"), ["memory", "media", "schedule"]);
        // A listed selection replaces the default; it does not add to it.
        assert_eq!(
            plain.session_tools("b"),
            [
                "memory_read",
                "memory_list",
                "memory_write",
                "session_status"
            ]
        );
    }

    #[test]
    fn tool_groups_and_search_settings_are_checked() {
        for (extra, message) in [
            (
                "[[users]]\nname = \"a\"\ntools = [\"exec\"]\n",
                "unknown tool group",
            ),
            (
                "[[users]]\nname = \"a\"\ntools = [\"memory\", \"memory\"]\n",
                "twice",
            ),
            (
                "[[users]]\nname = \"a\"\ntools = [\"web\"]\n",
                "no [web_search] section",
            ),
            ("[web_search]\nbackend = \"searxng\"\n", "url is required"),
            (
                "[web_search]\nbackend = \"brave\"\n",
                "api_key_env is required",
            ),
            (
                "[web_search]\nbackend = \"bing\"\n",
                "unknown web_search.backend",
            ),
        ] {
            let error = with_users(extra).unwrap_err();
            assert!(format!("{error:#}").contains(message), "{error:#}");
        }
        with_users(
            "[web_search]\nbackend = \"searxng\"\nurl = \"https://s.example\"\n\
[[users]]\nname = \"a\"\ntools = [\"web\"]\nshell = \"unrestricted\"\n",
        )
        .unwrap();
        // `shell` is not a tool group, and the error says where it goes.
        let error = with_users("[[users]]\nname = \"a\"\ntools = [\"shell\"]\n").unwrap_err();
        assert!(
            format!("{error:#}").contains("separate `shell` setting"),
            "{error:#}"
        );
        assert!(with_users("[[users]]\nname = \"a\"\nshell = \"sudo\"\n").is_err());
    }

    #[test]
    fn skills_need_good_names_and_the_daemon_s_skills_turned_on() {
        let temporary = tempfile::TempDir::new().unwrap();
        let xshell = temporary.path().join("xshell.toml");
        let config = |skills: &str, xshell_config: Option<&std::path::Path>| -> Config {
            let extra = xshell_config
                .map(|path| format!("xshell_config = \"{}\"\n", path.display()))
                .unwrap_or_default();
            toml::from_str(&format!(
                "workspace = \"/w\"\nstate_directory = \"/s\"\n{extra}[model]\n\
provider = \"p\"\nmodel = \"m\"\nbase_url = \"u\"\n[[users]]\nname = \"rich\"\n{skills}"
            ))
            .unwrap()
        };
        for (skills, problem) in [
            ("skills = [\"Yapcad\"]", "not a skill name"),
            ("skills = [\"../x\"]", "not a skill name"),
            ("skills = [\"yapcad\", \"yapcad\"]", "twice"),
        ] {
            let error = config(skills, None).validate().unwrap_err();
            assert!(
                format!("{error:#}").contains(problem),
                "{skills}: {error:#}"
            );
        }
        let many: Vec<String> = (0..=MAX_USER_SKILLS).map(|i| format!("\"s{i}\"")).collect();
        assert!(
            config(&format!("skills = [{}]", many.join(", ")), None)
                .validate()
                .is_err()
        );

        // No skills: nothing to check.
        config("", None).check_skills().unwrap();
        config("skills = []", None).check_skills().unwrap();
        let skilled = "skills = [\"yapcad\", \"print-farm\"]";
        let skilled_config = config(skilled, None);
        skilled_config.validate().unwrap();
        assert_eq!(skilled_config.skills_for("rich"), ["yapcad", "print-farm"]);
        let error = skilled_config.check_skills().unwrap_err();
        assert!(
            error.to_string().contains("[session_fabric.skills]"),
            "{error:#}"
        );
        for contents in ["", "[session_fabric.skills]\nenabled = false\n"] {
            std::fs::write(&xshell, contents).unwrap();
            assert!(config(skilled, Some(&xshell)).check_skills().is_err());
        }
        std::fs::write(&xshell, "[session_fabric.skills]\nenabled = true\n").unwrap();
        config(skilled, Some(&xshell)).check_skills().unwrap();
    }

    #[test]
    fn an_unrestricted_shell_needs_the_daemon_ceiling_raised() {
        let temporary = tempfile::TempDir::new().unwrap();
        let xshell = temporary.path().join("xshell.toml");
        let config = |shell: &str, xshell_config: Option<&std::path::Path>| -> Config {
            let extra = xshell_config
                .map(|path| format!("xshell_config = \"{}\"\n", path.display()))
                .unwrap_or_default();
            toml::from_str(&format!(
                "workspace = \"/w\"\nstate_directory = \"/s\"\n{extra}[model]\n\
provider = \"p\"\nmodel = \"m\"\nbase_url = \"u\"\n[[users]]\nname = \"rich\"\n{shell}"
            ))
            .unwrap()
        };
        // No shell users: nothing to check, with or without a file.
        config("", None).check_shell_ceiling().unwrap();
        let unrestricted = "shell = \"unrestricted\"\n";
        // No xshell configuration, or one that leaves the ceiling at ask.
        let error = config(unrestricted, None)
            .check_shell_ceiling()
            .unwrap_err();
        assert!(
            error.to_string().contains("max_approval = \"auto\""),
            "{error:#}"
        );
        for contents in ["", "[session_fabric]\nmax_approval = \"ask\"\n"] {
            std::fs::write(&xshell, contents).unwrap();
            assert!(
                config(unrestricted, Some(&xshell))
                    .check_shell_ceiling()
                    .is_err()
            );
        }
        std::fs::write(&xshell, "[session_fabric]\nmax_approval = \"auto\"\n").unwrap();
        config(unrestricted, Some(&xshell))
            .check_shell_ceiling()
            .unwrap();
    }

    #[test]
    fn heartbeat_settings_are_checked() {
        for (heartbeat, message) in [
            ("[heartbeat]\nevery_minutes = 1\n", "at least 5"),
            (
                "[heartbeat]\nevery_minutes = 30\nactive_hours = \"all day\"\n",
                "HH:MM-HH:MM",
            ),
        ] {
            let error = with_users(heartbeat).unwrap_err();
            assert!(format!("{error:#}").contains(message), "{error:#}");
        }
        with_users("[heartbeat]\nevery_minutes = 30\n").unwrap();
    }

    fn with_users(users: &str) -> Result<()> {
        let source = format!(
            "workspace = \"/w\"\nstate_directory = \"/s\"\n\
[model]\nprovider = \"ollama\"\nmodel = \"m\"\nbase_url = \"http://localhost:11434\"\n{users}"
        );
        toml::from_str::<Config>(&source)?.validate()
    }

    #[test]
    fn user_names_and_accounts_must_be_safe_and_unique() {
        with_users("[[users]]\nname = \"alice\"\ntelegram_id = 1\n").unwrap();
        for (users, message) in [
            ("[[users]]\nname = \"../bob\"\n", "must be 1 to 32"),
            ("[[users]]\nname = \"Alice\"\n", "must be 1 to 32"),
            ("[[users]]\nname = \"\"\n", "must be 1 to 32"),
            (
                "[[users]]\nname = \"a\"\n[[users]]\nname = \"a\"\n",
                "listed twice",
            ),
            (
                "[[users]]\nname = \"a\"\ntelegram_id = 7\n[[users]]\nname = \"b\"\ntelegram_id = 7\n",
                "more than one user",
            ),
        ] {
            let error = with_users(users).unwrap_err();
            assert!(format!("{error:#}").contains(message), "{users}: {error:#}");
        }
    }

    #[test]
    fn a_user_can_have_an_account_on_each_service_and_a_home() {
        let config: Config = toml::from_str(
            "workspace = \"/w\"\nstate_directory = \"/s\"\n\
[model]\nprovider = \"p\"\nmodel = \"m\"\nbase_url = \"u\"\n\
[mattermost]\nurl = \"https://chat.example\"\ntoken_env = \"T\"\n\
[[users]]\nname = \"rich\"\ntelegram_id = 7\nmattermost = \"rich.d\"\nhome = \"mattermost\"\n\
[[users]]\nname = \"pat\"\nmattermost = \"pat\"\n",
        )
        .unwrap();
        config.validate().unwrap();
        let rich = config.user_for(Service::Mattermost, "rich.d").unwrap();
        assert_eq!(rich.name, "rich");
        assert_eq!(
            config.user_for(Service::Telegram, "7").unwrap().name,
            "rich"
        );
        // An account on one service is not one on another.
        assert!(config.user_for(Service::Telegram, "rich.d").is_none());
        assert!(config.user_for(Service::Mattermost, "7").is_none());
        assert_eq!(
            rich.home(),
            Some((Service::Mattermost, "rich.d".to_owned()))
        );
        assert_eq!(
            config.user("pat").unwrap().home(),
            Some((Service::Mattermost, "pat".to_owned()))
        );

        for (users, message) in [
            (
                "[[users]]\nname = \"a\"\ntelegram_id = 1\nmattermost = \"a\"\n",
                "needs `home`",
            ),
            (
                "[[users]]\nname = \"a\"\ntelegram_id = 1\nhome = \"mattermost\"\n",
                "no Mattermost account",
            ),
            (
                "[[users]]\nname = \"a\"\nmattermost = \"@a\"\n",
                "without the @",
            ),
            (
                "[[users]]\nname = \"a\"\nmattermost = \"Alice\"\n",
                "lower-case",
            ),
            (
                "[[users]]\nname = \"a\"\nmattermost = \"x\"\n[[users]]\nname = \"b\"\nmattermost = \"x\"\n",
                "Mattermost account x belongs to more than one user",
            ),
            (
                "[mattermost]\nurl = \"chat.example\"\ntoken_env = \"T\"\n",
                "not a URL",
            ),
            (
                "[mattermost]\nurl = \"ftp://chat.example\"\ntoken_env = \"T\"\n",
                "https://",
            ),
        ] {
            let error = with_users(users).unwrap_err();
            assert!(format!("{error:#}").contains(message), "{users}: {error:#}");
        }
        // The same id on two services is two accounts.
        with_users(
            "[[users]]\nname = \"a\"\ntelegram_id = 5\n[[users]]\nname = \"b\"\nmattermost = \"5\"\n",
        )
        .unwrap();
    }

    #[test]
    fn users_get_the_default_models_unless_they_list_their_own() {
        let models = "default_models = [\"big\", \"small\"]\n\
[models.big]\nprovider = \"p\"\nmodel = \"b\"\nbase_url = \"u\"\nfallback = \"small\"\n\
[models.small]\nprovider = \"p\"\nmodel = \"s\"\nbase_url = \"u\"\n\
[models.work]\nprovider = \"p\"\nmodel = \"w\"\nbase_url = \"u\"\n";
        let config = |users: &str| -> Result<Config> {
            let config: Config = toml::from_str(&format!(
                "workspace = \"/w\"\nstate_directory = \"/s\"\n{models}{users}"
            ))?;
            config.validate()?;
            Ok(config)
        };
        let config =
            config("[[users]]\nname = \"a\"\n[[users]]\nname = \"b\"\nmodels = [\"work\"]\n")
                .unwrap();
        assert_eq!(config.models_for("a"), ["big", "small"]);
        // A user's own list replaces the default; it does not add to it.
        assert_eq!(config.models_for("b"), ["work"]);
        assert_eq!(config.model_named("work").unwrap().model, "w");
        assert!(config.model_named("default").is_none());

        // `[model]` alone is the one model, named `default`.
        let single = with_users("[[users]]\nname = \"a\"\n");
        single.unwrap();
        let legacy: Config = toml::from_str(
            "workspace = \"/w\"\nstate_directory = \"/s\"\n\
[model]\nprovider = \"p\"\nmodel = \"m\"\nbase_url = \"u\"\n[[users]]\nname = \"a\"\n",
        )
        .unwrap();
        assert_eq!(legacy.models_for("a"), ["default"]);
        assert_eq!(legacy.model_named("default").unwrap().model, "m");
    }

    #[test]
    fn model_lists_and_fallbacks_are_checked() {
        let model = |name: &str, extra: &str| {
            format!("[models.{name}]\nprovider = \"p\"\nmodel = \"m\"\nbase_url = \"u\"\n{extra}")
        };
        let check = |source: String| -> Result<()> {
            toml::from_str::<Config>(&format!(
                "workspace = \"/w\"\nstate_directory = \"/s\"\n{source}"
            ))?
            .validate()
        };
        let two = format!("{}{}", model("a", ""), model("b", ""));
        // One of [models] is enough without a default list.
        check(model("a", "")).unwrap();
        for (source, message) in [
            (String::new(), "there is no model"),
            (
                format!(
                    "[model]\nprovider = \"p\"\nmodel = \"m\"\nbase_url = \"u\"\n{}",
                    model("a", "")
                ),
                "not both",
            ),
            (two.clone(), "default_models must say"),
            (format!("default_models = []\n{two}"), "lists no models"),
            (
                format!("default_models = [\"a\", \"c\"]\n{two}"),
                "\"c\", which is not a model",
            ),
            (format!("default_models = [\"a\", \"a\"]\n{two}"), "twice"),
            (model("Big", ""), "model name \"Big\""),
            (model("a", "fallback = \"a\"\n"), "falls back to itself"),
            (
                model("a", "fallback = \"z\"\n"),
                "falls back to \"z\", which is not a model",
            ),
            // A fallback must be one the user may use.
            (
                format!(
                    "default_models = [\"a\"]\n{}{}",
                    model("a", "fallback = \"b\"\n"),
                    model("b", "")
                ),
                "must have \"b\" too",
            ),
            (
                format!(
                    "default_models = [\"a\", \"b\"]\n{two}[[users]]\nname = \"u\"\nmodels = [\"x\"]\n"
                ),
                "user \"u\" lists \"x\"",
            ),
            (
                format!(
                    "{}[models.a.anthropic]\neffort = \"high\"\n",
                    model("a", "")
                ),
                "[models.a.anthropic] applies only",
            ),
            (
                model("a", "subagent_model = \"z\"\n"),
                "[models.a] has subagent_model = \"z\", which is not a model",
            ),
            (
                "[model]\nprovider = \"p\"\nmodel = \"m\"\nbase_url = \"u\"\ntool_model = \"b\"\n"
                    .to_owned(),
                "name subagent models in [models.NAME] sections",
            ),
        ] {
            let error = check(source.clone()).unwrap_err();
            assert!(
                format!("{error:#}").contains(message),
                "{source}: {error:#}"
            );
        }
    }

    #[test]
    fn a_models_subagent_models_ride_on_its_binding() {
        let config: Config = toml::from_str(
            "workspace = \"/w\"\nstate_directory = \"/s\"\n\
default_models = [\"big\", \"plain\"]\n\
[models.big]\nprovider = \"p\"\nmodel = \"big-1\"\nbase_url = \"u\"\n\
subagent_model = \"small\"\ntool_model = \"actor\"\n\
[models.plain]\nprovider = \"p\"\nmodel = \"plain-1\"\nbase_url = \"u\"\n\
[models.small]\nprovider = \"p\"\nmodel = \"small-1\"\nbase_url = \"u\"\n\
tool_model = \"big\"\n\
[models.actor]\nprovider = \"p\"\nmodel = \"actor-1\"\nbase_url = \"u\"\n\
[[users]]\nname = \"a\"\n[[users]]\nname = \"b\"\nmodels = [\"plain\"]\n\
[[users]]\nname = \"c\"\nmodels = [\"plain\"]\ntools = [\"memory\", \"subagents\"]\n",
        )
        .unwrap();
        config.validate().unwrap();
        let subagents = config.binding("big").unwrap().subagents.unwrap();
        // Bound as models of their own: small's tool model is not passed on,
        // since a subagent does not delegate.
        let reader = subagents.default.unwrap();
        assert_eq!(reader.model, "small-1");
        assert!(reader.subagents.is_none());
        assert_eq!(subagents.inherit.unwrap().model, "actor-1");
        assert!(config.binding("plain").unwrap().subagents.is_none());
        assert!(config.binding("nothing").is_none());

        // Delegation is offered to users who have a model with subagent
        // models, and to anyone who asks for it.
        let delegates = |user: &str| {
            config
                .session_tools(user)
                .contains(&"delegate_task".to_owned())
        };
        assert!(delegates("a"));
        assert!(!delegates("b"));
        assert!(delegates("c"));
    }

    #[test]
    fn paths_must_be_absolute_and_unknown_keys_are_refused() {
        let relative = "workspace = \"w\"\nstate_directory = \"/s\"\n\
[model]\nprovider = \"p\"\nmodel = \"m\"\nbase_url = \"u\"\n";
        let error = toml::from_str::<Config>(relative)
            .unwrap()
            .validate()
            .unwrap_err();
        assert!(error.to_string().contains("absolute"));
        assert!(toml::from_str::<Config>(&format!("{relative}tokn = 1\n")).is_err());
    }

    #[test]
    fn anthropic_settings_reach_the_binding_and_are_checked() {
        let model = |provider: &str, anthropic: &str| -> Result<Config> {
            let config: Config = toml::from_str(&format!(
                "workspace = \"/w\"\nstate_directory = \"/s\"\n\
[model]\nprovider = \"{provider}\"\nmodel = \"m\"\nbase_url = \"https://u\"\n\
[model.anthropic]\n{anthropic}"
            ))?;
            config.validate()?;
            Ok(config)
        };
        let config = model(
            "anthropic",
            "effort = \"medium\"\ncontext_management = \"compact\"\n",
        )
        .unwrap();
        let binding = config.model_named("default").unwrap().binding();
        assert_eq!(binding.anthropic.effort.as_deref(), Some("medium"));
        assert!(binding.anthropic.compacts_on_server());
        assert!(!binding.api_key_command);

        // A value the provider would refuse fails at startup, not each turn.
        let error = model("anthropic", "effort = \"loud\"\n").unwrap_err();
        assert!(
            format!("{error:#}").contains("[model.anthropic]"),
            "{error:#}"
        );
        // Anthropic settings on another provider are a mistake.
        let error = model("openai", "effort = \"medium\"\n").unwrap_err();
        assert!(error.to_string().contains("only to provider"), "{error:#}");
        // Unknown names are refused, as everywhere else in the file.
        assert!(model("anthropic", "efort = \"medium\"\n").is_err());
    }
}
