//! `sybild`: the assistant's daemon and gateway in one process.

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::Arc;
use std::thread;
use xshell_gateway::config::Config;
use xshell_gateway::directory::Directory;
use xshell_gateway::gateway::{Gateway, Service, Transport};
use xshell_gateway::mattermost::Mattermost;
use xshell_gateway::models::Models;
use xshell_gateway::schedule::ScheduleStore;
use xshell_gateway::telegram::Telegram;

#[derive(Debug, Parser)]
#[command(version, about = "A multi-user chat assistant built on xshell")]
struct Arguments {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Run the session daemon and the chat gateway until stopped.
    Run {
        #[arg(long)]
        config: PathBuf,
    },
    /// Check a configuration file and report what it sets up.
    Check {
        #[arg(long)]
        config: PathBuf,
    },
    /// Run an xshelld command against this build, such as `probe` or
    /// `serve-stdio`: sybild daemon -- --state-directory DIR probe
    Daemon {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        arguments: Vec<OsString>,
    },
}

fn main() -> Result<()> {
    match Arguments::parse().command {
        Command::Run { config } => run(Config::load(&config)?),
        Command::Check { config } => check(&Config::load(&config)?),
        Command::Daemon { arguments } => {
            let mut command_line = vec![OsString::from("sybild")];
            command_line.extend(arguments);
            xshell_session::daemon::Daemon::new().run_with_args(command_line)
        }
    }
}

fn run(config: Config) -> Result<()> {
    config.check_shell_ceiling()?;
    config.check_skills()?;
    let config = Arc::new(config);
    let directory = Arc::new(Directory::default());
    let store = Arc::new(ScheduleStore::new(&config.workspace));
    let models = Arc::new(Models::load(Arc::clone(&config)));
    let daemon = xshell_gateway::daemon(
        &config,
        Arc::clone(&directory),
        Arc::clone(&store),
        Arc::clone(&models),
    )?;
    // Read the token before anything starts, so a missing one stops the
    // process instead of leaving a daemon nobody can talk to.
    let mut transports: Vec<Arc<dyn Transport>> = Vec::new();
    if let Some(telegram) = &config.telegram {
        transports.push(Arc::new(Telegram::from_env(&telegram.token_env)?));
    }
    if let Some(mattermost) = &config.mattermost {
        let usernames = config
            .users
            .iter()
            .filter_map(|user| user.mattermost.clone())
            .collect();
        transports.push(Arc::new(Mattermost::from_config(mattermost, usernames)?));
    }
    for user in &config.users {
        for (service, _) in user.accounts() {
            let configured = match service {
                Service::Telegram => config.telegram.is_some(),
                Service::Mattermost => config.mattermost.is_some(),
            };
            if !configured {
                eprintln!(
                    "sybild: {} has a {service} account, but {service} is not configured",
                    user.name
                );
            }
        }
    }
    if transports.is_empty() {
        eprintln!("sybild: no chat service is configured; running the session daemon only");
    } else {
        let gateway = Gateway::new(Arc::clone(&config), directory, store, models, transports)?;
        // The gateway is a thread of the daemon's own process, which is
        // what lets it connect: the daemon refuses its child processes.
        thread::Builder::new()
            .name("gateway".into())
            .spawn(move || {
                tokio::runtime::Builder::new_multi_thread()
                    .enable_all()
                    .build()
                    .expect("cannot start the gateway's runtime")
                    .block_on(gateway.run());
            })
            .context("cannot start the gateway thread")?;
    }
    // The daemon owns the process from here: it handles SIGTERM and SIGINT
    // and returns once its sessions are drained. The gateway thread ends
    // with the process.
    daemon.run_with_args(xshell_gateway::daemon_arguments(&config))
}

fn check(config: &Config) -> Result<()> {
    println!("workspace: {}", config.workspace.display());
    for name in ["SOUL.md", "IDENTITY.md", "AGENTS.md"] {
        let present = config.workspace.join(name).is_file();
        println!("  {name}: {}", if present { "found" } else { "missing" });
    }
    println!("state directory: {}", config.state_directory.display());
    let names: Vec<String> = match &config.model {
        Some(_) => vec![xshell_gateway::config::DEFAULT_MODEL_NAME.to_owned()],
        None => config.models.keys().cloned().collect(),
    };
    println!("models:");
    for name in &names {
        let model = config.model_named(name).expect("a configured model");
        println!(
            "  {name}: {} {} at {}{}",
            model.provider,
            model.model,
            model.base_url,
            model
                .fallback
                .as_deref()
                .map(|fallback| format!(", falls back to {fallback}"))
                .unwrap_or_default()
        );
        if model.vision {
            println!("    takes images");
        }
        if let Some(reader) = &model.subagent_model {
            println!("    subagents on {reader}");
        }
        if let Some(actor) = &model.tool_model {
            println!("    subagents that use tools on {actor}");
        }
    }
    match &config.telegram {
        Some(telegram) => {
            let set = std::env::var_os(&telegram.token_env).is_some_and(|token| !token.is_empty());
            println!(
                "telegram: token from {} ({})",
                telegram.token_env,
                if set { "set" } else { "NOT SET" }
            );
        }
        None => println!("telegram: not configured"),
    }
    match &config.mattermost {
        Some(mattermost) => {
            let set =
                std::env::var_os(&mattermost.token_env).is_some_and(|token| !token.is_empty());
            println!(
                "mattermost: {}, token from {} ({})",
                mattermost.url,
                mattermost.token_env,
                if set { "set" } else { "NOT SET" }
            );
            if let Err(problem) = xshell_gateway::tls::client_config(mattermost.ca_file.as_deref())
            {
                println!("PROBLEM: {problem:#}");
            }
        }
        None => println!("mattermost: not configured"),
    }
    match &config.heartbeat {
        Some(heartbeat) => println!(
            "heartbeat: every {} minutes{}",
            heartbeat.every_minutes,
            heartbeat
                .active_hours
                .as_deref()
                .map(|hours| format!(", {hours} local time"))
                .unwrap_or_default()
        ),
        None => println!("heartbeat: off"),
    }
    match &config.web_search {
        Some(search) => println!("web search: {}", search.backend),
        None => println!("web search: off"),
    }
    println!("users: {}", config.users.len());
    for user in &config.users {
        let accounts: Vec<String> = user
            .accounts()
            .into_iter()
            .map(|(service, account)| {
                let home = match user.home {
                    Some(home) if home == service => " (home)",
                    _ => "",
                };
                format!("{service} {account}{home}")
            })
            .collect();
        let account = match accounts.is_empty() {
            true => "no chat account".to_owned(),
            false => accounts.join(", "),
        };
        println!(
            "  {} ({account}): models {}; {}{}",
            user.name,
            config.models_for(&user.name).join(", "),
            config.tool_groups(&user.name).join(", "),
            match user.shell {
                Some(_) => ", UNRESTRICTED SHELL",
                None => "",
            }
        );
        let skills = config.skills_for(&user.name);
        if !skills.is_empty() {
            println!("    skills: {}", skills.join(", "));
        }
    }
    if let Err(problem) = config.check_shell_ceiling() {
        println!("PROBLEM: {problem:#}");
    }
    if let Err(problem) = config.check_skills() {
        println!("PROBLEM: {problem:#}");
    }
    Ok(())
}
