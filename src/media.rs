//! `chat_send_file`: the agent sends a file into the chat it is answering,
//! while its turn runs, and the chat shows it as what it is: an image, a
//! video, an audio clip, or a file to download.
//!
//! Which files may go out:
//!
//! - A user without a shell: only files in their own memory directory (put
//!   renders and generated files in `outbox/` there).
//! - A user with a shell: any file their shell could read, except the
//!   gateway's own state, the xshell configuration, and the usual places for
//!   keys and credentials. A shell can already read those; this keeps a
//!   misled agent from posting one into a chat.
//!
//! A file's kind comes from its first bytes, never from its name.

use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use serde_json::json;
use xshell_core::ToolDefinition;
use xshell_execution::{ProvidedTool, ToolAccess, ToolApproval, ToolContext, ToolProvider};

use crate::config::Config;
use crate::directory::{ChatTarget, Directory};
use crate::workspace::Workspace;

pub const TOOL_NAMES: [&str; 1] = ["chat_send_file"];

/// The largest file sent: Telegram's limit for a bot's upload.
pub const MAX_FILE_BYTES: u64 = 50 * 1024 * 1024;
/// The longest caption: Telegram's limit.
pub const MAX_CAPTION_CHARS: usize = 1024;

/// How a chat should show a file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Image,
    /// An animated GIF.
    Animation,
    Video,
    Audio,
    /// Ogg Opus: a voice note.
    Voice,
    /// Anything else: a file to download.
    Document,
}

impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Image => "image",
            Self::Animation => "animation",
            Self::Video => "video",
            Self::Audio => "audio",
            Self::Voice => "voice note",
            Self::Document => "file",
        }
    }
}

/// A file on its way to a chat.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutgoingFile {
    pub name: String,
    pub mime: String,
    pub kind: Kind,
    pub bytes: Vec<u8>,
    pub caption: Option<String>,
}

/// A file's kind and media type, from its first bytes.
pub fn sniff(bytes: &[u8]) -> (Kind, &'static str) {
    let starts = |prefix: &[u8]| bytes.starts_with(prefix);
    let at = |offset: usize, tag: &[u8]| bytes.get(offset..offset + tag.len()) == Some(tag);
    if starts(b"\x89PNG\r\n\x1a\n") {
        (Kind::Image, "image/png")
    } else if starts(b"\xff\xd8\xff") {
        (Kind::Image, "image/jpeg")
    } else if starts(b"GIF87a") || starts(b"GIF89a") {
        (Kind::Animation, "image/gif")
    } else if starts(b"RIFF") && at(8, b"WEBP") {
        (Kind::Image, "image/webp")
    } else if starts(b"RIFF") && at(8, b"WAVE") {
        (Kind::Audio, "audio/wav")
    } else if at(4, b"ftyp") {
        match bytes.get(8..12) {
            Some(b"M4A ") | Some(b"M4B ") => (Kind::Audio, "audio/mp4"),
            Some(b"qt  ") => (Kind::Video, "video/quicktime"),
            _ => (Kind::Video, "video/mp4"),
        }
    } else if starts(b"\x1a\x45\xdf\xa3") {
        (Kind::Video, "video/webm")
    } else if starts(b"OggS") {
        if bytes
            .windows(8)
            .take(64)
            .any(|window| window == b"OpusHead")
        {
            (Kind::Voice, "audio/ogg")
        } else {
            (Kind::Audio, "audio/ogg")
        }
    } else if starts(b"ID3") || starts(b"\xff\xfb") || starts(b"\xff\xf3") || starts(b"\xff\xf2") {
        (Kind::Audio, "audio/mpeg")
    } else if starts(b"fLaC") {
        (Kind::Audio, "audio/flac")
    } else if starts(b"%PDF-") {
        (Kind::Document, "application/pdf")
    } else if std::str::from_utf8(&bytes[..bytes.len().min(4096)]).is_ok() {
        (Kind::Document, "text/plain")
    } else {
        (Kind::Document, "application/octet-stream")
    }
}

/// Names a key or credential file has; such a file is never sent.
fn looks_like_a_secret(path: &Path) -> bool {
    let secret_directory = path.components().any(|component| {
        matches!(
            component,
            Component::Normal(name) if [".ssh", ".gnupg", ".aws", "secrets", ".password-store"]
                .iter()
                .any(|secret| name == *secret)
        )
    });
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    let secret_name = name.starts_with("id_rsa")
        || name.starts_with("id_ed25519")
        || name.starts_with("id_ecdsa")
        || name.starts_with("id_dsa")
        || [
            ".pem",
            ".key",
            ".p12",
            ".pfx",
            ".keychain",
            ".keychain-db",
            ".kdbx",
        ]
        .iter()
        .any(|extension| name.ends_with(extension))
        || [
            ".netrc",
            ".env",
            ".pgpass",
            "credentials",
            "credentials.json",
        ]
        .contains(&name.as_str());
    secret_directory || secret_name
}

/// The file `requested` names for `user`, if it may be sent.
///
/// A relative path is in the user's memory directory. Links are followed
/// before the rules are applied, so a link cannot lead around them.
pub fn resolve(
    config: &Config,
    workspace: &Workspace,
    user: &str,
    requested: &str,
) -> Result<PathBuf> {
    let home_directory = workspace.ensure_user(user)?;
    let has_shell = config.shell(user).is_some();
    let requested = Path::new(requested);
    let path = match requested.strip_prefix("~") {
        Ok(rest) if has_shell => {
            PathBuf::from(std::env::var_os("HOME").context("HOME is not set")?).join(rest)
        }
        _ if requested.is_absolute() => requested.to_path_buf(),
        _ => home_directory.join(requested),
    };
    let path = path
        .canonicalize()
        .with_context(|| format!("there is no file {}", requested.display()))?;
    let memory = home_directory.canonicalize()?;
    if has_shell {
        let protected = [
            Some(config.state_directory.clone()),
            config.xshell_config.clone(),
        ];
        for place in protected.into_iter().flatten() {
            if let Ok(place) = place.canonicalize()
                && path.starts_with(&place)
            {
                bail!(
                    "{} is the gateway's own and is not sent",
                    requested.display()
                );
            }
        }
        if looks_like_a_secret(&path) {
            bail!(
                "{} looks like a key or credentials file, so it is not sent",
                requested.display()
            );
        }
    } else if !path.starts_with(&memory) {
        bail!(
            "only files in your own memory are sent; put the file under outbox/ there, such as \
             outbox/{}",
            requested
                .file_name()
                .map_or_else(|| "render.png".into(), |name| name.to_string_lossy())
        );
    }
    let metadata = std::fs::metadata(&path)?;
    if !metadata.is_file() {
        bail!("{} is not a file", requested.display());
    }
    if metadata.len() > MAX_FILE_BYTES {
        bail!(
            "{} is {} MB; the most a chat takes is {} MB",
            requested.display(),
            metadata.len() / (1024 * 1024),
            MAX_FILE_BYTES / (1024 * 1024)
        );
    }
    if metadata.len() == 0 {
        bail!("{} is empty", requested.display());
    }
    Ok(path)
}

pub struct MediaProvider {
    config: Arc<Config>,
    workspace: Workspace,
    directory: Arc<Directory>,
}

impl MediaProvider {
    pub fn new(config: Arc<Config>, workspace: Workspace, directory: Arc<Directory>) -> Self {
        Self {
            config,
            workspace,
            directory,
        }
    }
}

#[async_trait]
impl ToolProvider for MediaProvider {
    fn name(&self) -> &str {
        "media"
    }

    fn tools(&self) -> Vec<ProvidedTool> {
        vec![ProvidedTool {
            definition: ToolDefinition {
                name: TOOL_NAMES[0].into(),
                description: "Send a file into this chat now: an image, video or audio clip is \
                              shown as one, anything else as a file to download. A relative path \
                              is in your memory; save files you make under outbox/ there. At most \
                              50 MB."
                    .into(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "path": {"type": "string", "description": "The file to send."},
                        "caption": {
                            "type": "string",
                            "description": "Optional text shown with it, at most 1024 characters."
                        }
                    },
                    "required": ["path"],
                    "additionalProperties": false
                }),
            },
            // It sends something out: not for read-only subagents.
            access: ToolAccess::ReadWrite,
            approval: ToolApproval::NotRequired,
        }]
    }

    async fn call(&self, _tool: &str, context: ToolContext) -> Result<String> {
        let user = context
            .session_id
            .as_deref()
            .and_then(|session| self.directory.user_for(session))
            .context("this session has no user, so no chat to send to")?;
        let text = |key: &str| context.arguments.get(key).and_then(|value| value.as_str());
        let requested = text("path").context("path is required")?.to_owned();
        let caption = text("caption")
            .map(|caption| caption.chars().take(MAX_CAPTION_CHARS).collect::<String>())
            .filter(|caption| !caption.trim().is_empty());
        let config = Arc::clone(&self.config);
        let workspace = self.workspace.clone();
        let (path, bytes) = {
            let user = user.clone();
            let requested = requested.clone();
            tokio::task::spawn_blocking(move || -> Result<(PathBuf, Vec<u8>)> {
                let path = resolve(&config, &workspace, &user, &requested)?;
                let bytes = std::fs::read(&path)?;
                Ok((path, bytes))
            })
            .await
            .context("reading the file stopped")??
        };
        let (kind, mime) = sniff(&bytes);
        let name = path.file_name().map_or_else(
            || "file".to_owned(),
            |name| name.to_string_lossy().into_owned(),
        );
        let size = bytes.len();
        let file = OutgoingFile {
            name: name.clone(),
            mime: mime.to_owned(),
            kind,
            bytes,
            caption,
        };
        let (service, chat) = match self.directory.chat(&user) {
            Some(ChatTarget::Chat(service, chat)) => (service, chat),
            Some(ChatTarget::Home(service, account)) => {
                let transport = self
                    .directory
                    .transport(service)
                    .with_context(|| format!("{service} is not running"))?;
                (service, transport.direct_chat(&account).await?)
            }
            None => bail!("there is no chat to send to"),
        };
        let transport = self
            .directory
            .transport(service)
            .with_context(|| format!("{service} is not running"))?;
        transport.send_file(&chat, &file).await?;
        Ok(format!(
            "sent {name} ({}, {}) to the chat",
            kind.as_str(),
            human_size(size)
        ))
    }
}

fn human_size(bytes: usize) -> String {
    match bytes {
        0..1024 => format!("{bytes} bytes"),
        1024..1_048_576 => format!("{:.0} KB", bytes as f64 / 1024.0),
        _ => format!("{:.1} MB", bytes as f64 / 1_048_576.0),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_file_s_kind_comes_from_its_bytes() {
        let red =
            std::fs::read(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/red.png"))
                .unwrap();
        assert_eq!(sniff(&red), (Kind::Image, "image/png"));
        assert_eq!(sniff(b"\xff\xd8\xff\xe0rest"), (Kind::Image, "image/jpeg"));
        assert_eq!(sniff(b"GIF89a.."), (Kind::Animation, "image/gif"));
        assert_eq!(sniff(b"RIFF\0\0\0\0WEBPVP8 "), (Kind::Image, "image/webp"));
        assert_eq!(sniff(b"RIFF\0\0\0\0WAVEfmt "), (Kind::Audio, "audio/wav"));
        assert_eq!(sniff(b"\0\0\0\x18ftypisom...."), (Kind::Video, "video/mp4"));
        assert_eq!(sniff(b"\0\0\0\x18ftypM4A ...."), (Kind::Audio, "audio/mp4"));
        assert_eq!(
            sniff(b"OggS\0\x02........OpusHead"),
            (Kind::Voice, "audio/ogg")
        );
        assert_eq!(sniff(b"ID3\x04\0\0"), (Kind::Audio, "audio/mpeg"));
        assert_eq!(sniff(b"%PDF-1.7"), (Kind::Document, "application/pdf"));
        assert_eq!(sniff(b"plain notes\n"), (Kind::Document, "text/plain"));
        // A name says nothing: PNG bytes are an image whatever it is called.
        assert_eq!(
            sniff(b"\x00\x01\xfe\xff"),
            (Kind::Document, "application/octet-stream")
        );
    }

    fn config(root: &Path, shell: bool) -> Config {
        let shell = if shell {
            "shell = \"unrestricted\"\n"
        } else {
            ""
        };
        toml::from_str(&format!(
            "workspace = \"{workspace}\"\nstate_directory = \"{state}\"\n[model]\nprovider = \
             \"p\"\nmodel = \"m\"\nbase_url = \"u\"\n[[users]]\nname = \"alice\"\n{shell}\
             [[users]]\nname = \"bob\"\n",
            workspace = root.join("workspace").display(),
            state = root.join("state").display(),
        ))
        .unwrap()
    }

    #[test]
    fn without_a_shell_only_the_user_s_own_memory_is_sent() {
        let temporary = tempfile::TempDir::new().unwrap();
        let root = temporary.path().canonicalize().unwrap();
        let config = config(&root, false);
        let workspace = Workspace::new(config.workspace.clone());
        let alice = workspace.ensure_user("alice").unwrap();
        let bob = workspace.ensure_user("bob").unwrap();
        std::fs::create_dir_all(alice.join("outbox")).unwrap();
        std::fs::write(alice.join("outbox/plot.png"), b"\x89PNG\r\n\x1a\nxx").unwrap();
        std::fs::write(bob.join("MEMORY.md"), "bob's").unwrap();
        std::fs::write(root.join("elsewhere.txt"), "x").unwrap();
        std::os::unix::fs::symlink(bob.join("MEMORY.md"), alice.join("outbox/link.md")).unwrap();

        assert_eq!(
            resolve(&config, &workspace, "alice", "outbox/plot.png").unwrap(),
            alice.join("outbox/plot.png")
        );
        for (path, problem) in [
            ("../bob/MEMORY.md", "only files in your own memory"),
            ("outbox/link.md", "only files in your own memory"),
            (
                root.join("elsewhere.txt").to_str().unwrap(),
                "only files in your own memory",
            ),
            ("outbox/missing.png", "there is no file"),
            ("outbox", "is not a file"),
        ] {
            let error = resolve(&config, &workspace, "alice", path).unwrap_err();
            assert!(format!("{error:#}").contains(problem), "{path}: {error:#}");
        }
    }

    #[test]
    fn with_a_shell_anything_but_the_gateway_s_state_and_keys_is_sent() {
        let temporary = tempfile::TempDir::new().unwrap();
        let root = temporary.path().canonicalize().unwrap();
        let config = config(&root, true);
        let workspace = Workspace::new(config.workspace.clone());
        workspace.ensure_user("alice").unwrap();
        for (path, content) in [
            ("project/render.png", "x"),
            ("state/sessions.json", "{}"),
            ("home/.ssh/id_ed25519", "key"),
            ("home/secrets/anthropic", "sk"),
            ("project/server.pem", "cert"),
            ("project/.env", "TOKEN=1"),
        ] {
            let file = root.join(path);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, content).unwrap();
        }
        let path = |relative: &str| root.join(relative).to_str().unwrap().to_owned();
        assert!(resolve(&config, &workspace, "alice", &path("project/render.png")).is_ok());
        for (relative, problem) in [
            ("state/sessions.json", "the gateway's own"),
            ("home/.ssh/id_ed25519", "key or credentials"),
            ("home/secrets/anthropic", "key or credentials"),
            ("project/server.pem", "key or credentials"),
            ("project/.env", "key or credentials"),
        ] {
            let error = resolve(&config, &workspace, "alice", &path(relative)).unwrap_err();
            assert!(
                format!("{error:#}").contains(problem),
                "{relative}: {error:#}"
            );
        }
    }
}
