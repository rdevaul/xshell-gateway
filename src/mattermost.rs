//! Mattermost, as a [`Transport`], through a bot account.
//!
//! Posts arrive over the WebSocket API and answers go out through the REST
//! API, both on connections the gateway opens: it opens no listening port.
//! Only direct messages are handled. A post in a channel or a group message
//! is ignored, because it would mix several people into one user's memory.
//!
//! Users are configured by username. Each time the transport connects, it
//! looks up their ids, and it matches a post's sender by id. A post from
//! anyone else is passed on as `id:USER_ID`, which is no user's account, so
//! the gateway refuses it.
//!
//! Files posted with a message come with it as [`Attachment`]s, fetched
//! later through the REST API.
//!
//! When the WebSocket drops, the transport reconnects and fetches what was
//! posted in the configured users' direct channels in the meantime. Posts
//! sent while `sybild` was not running are not fetched.

use crate::gateway::{Attachment, Inbound, Service, Transport, chunks};
use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use std::collections::{HashMap, VecDeque};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::{Connector, MaybeTlsStream, WebSocketStream};

/// Mattermost's default limit on one post, in characters.
const MAX_MESSAGE_CHARS: usize = 16383;
/// With nothing from the server for this long, the transport pings it, and
/// after as long again with nothing, reconnects.
const QUIET: Duration = Duration::from_secs(60);
/// How long the server has to accept the WebSocket's token.
const HELLO_TIMEOUT: Duration = Duration::from_secs(30);
/// How many post ids are remembered, so a post fetched after a reconnect
/// that also arrived over the WebSocket is handled once.
const SEEN_POSTS: usize = 512;

type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

pub struct Mattermost {
    http: reqwest::Client,
    /// `https://HOST/api/v4`.
    api: String,
    /// `wss://HOST/api/v4/websocket`.
    websocket: String,
    token: String,
    tls: Arc<rustls::ClientConfig>,
    /// The configured users' usernames.
    usernames: Vec<String>,
    receiving: tokio::sync::Mutex<Receiving>,
    accounts: Mutex<Accounts>,
}

#[derive(Default)]
struct Receiving {
    socket: Option<Socket>,
    /// The newest post time seen, in the server's milliseconds; set at the
    /// first connection. After a reconnect, posts since then are fetched.
    since: Option<i64>,
    seen: VecDeque<String>,
}

/// What the transport has looked up on the server.
#[derive(Default)]
struct Accounts {
    /// The bot's own user id.
    me: Option<String>,
    /// Configured users' usernames, by user id.
    usernames: HashMap<String, String>,
    /// Their direct channels with the bot, by username.
    directs: HashMap<String, String>,
}

impl Mattermost {
    /// A client for the server in `config`, for the users with these
    /// usernames, with the bot token from the environment.
    pub fn from_config(config: &crate::config::Mattermost, usernames: Vec<String>) -> Result<Self> {
        let token = std::env::var(&config.token_env)
            .ok()
            .filter(|token| !token.is_empty())
            .with_context(|| {
                format!(
                    "the Mattermost token variable {} is not set",
                    config.token_env
                )
            })?;
        Self::new(&config.url, &token, config.ca_file.as_deref(), usernames)
    }

    pub fn new(
        url: &str,
        token: &str,
        ca_file: Option<&Path>,
        usernames: Vec<String>,
    ) -> Result<Self> {
        let base = url.trim_end_matches('/');
        let websocket = if let Some(rest) = base.strip_prefix("https://") {
            format!("wss://{rest}/api/v4/websocket")
        } else if let Some(rest) = base.strip_prefix("http://") {
            format!("ws://{rest}/api/v4/websocket")
        } else {
            bail!("mattermost.url must start with https://");
        };
        let tls = crate::tls::client_config(ca_file)?;
        let http = reqwest::Client::builder()
            .use_preconfigured_tls((*tls).clone())
            .connect_timeout(Duration::from_secs(15))
            .timeout(Duration::from_secs(30))
            .build()
            .context("cannot build the HTTP client")?;
        Ok(Self {
            http,
            api: format!("{base}/api/v4"),
            websocket,
            token: token.to_owned(),
            tls,
            usernames,
            receiving: tokio::sync::Mutex::new(Receiving::default()),
            accounts: Mutex::new(Accounts::default()),
        })
    }

    async fn call<R: DeserializeOwned>(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<Value>,
    ) -> Result<R> {
        let mut request = self
            .http
            .request(method.clone(), format!("{}{path}", self.api))
            .bearer_auth(&self.token);
        if let Some(body) = body {
            request = request.json(&body);
        }
        let response = request
            .send()
            .await
            .with_context(|| format!("Mattermost {method} {path} failed"))?;
        let status = response.status();
        if !status.is_success() {
            let reason = response
                .json::<Value>()
                .await
                .ok()
                .and_then(|body| body.get("message")?.as_str().map(str::to_owned))
                .unwrap_or_else(|| "no reason given".into());
            if status == reqwest::StatusCode::UNAUTHORIZED {
                bail!("Mattermost refused the bot token: {reason}");
            }
            bail!("Mattermost {method} {path} was refused ({status}): {reason}");
        }
        response
            .json()
            .await
            .with_context(|| format!("Mattermost {method} {path} sent an unreadable reply"))
    }

    fn accounts(&self) -> std::sync::MutexGuard<'_, Accounts> {
        self.accounts
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    async fn me(&self) -> Result<String> {
        if let Some(me) = self.accounts().me.clone() {
            return Ok(me);
        }
        let me: User = self.call(reqwest::Method::GET, "/users/me", None).await?;
        self.accounts().me = Some(me.id.clone());
        Ok(me.id)
    }

    /// Look up the bot and the configured users, and open each user's
    /// direct channel with the bot.
    async fn look_up_accounts(&self) -> Result<()> {
        let me: User = self.call(reqwest::Method::GET, "/users/me", None).await?;
        self.accounts().me = Some(me.id.clone());
        let found: Vec<User> = self
            .call(
                reqwest::Method::POST,
                "/users/usernames",
                Some(json!(self.usernames)),
            )
            .await?;
        for username in &self.usernames {
            if !found.iter().any(|user| &user.username == username) {
                eprintln!("gateway: Mattermost has no user {username:?}");
            }
        }
        let mut usernames = HashMap::new();
        let mut directs = HashMap::new();
        for user in found {
            let channel = self.open_direct(&me.id, &user.id).await?;
            directs.insert(user.username.clone(), channel);
            usernames.insert(user.id, user.username);
        }
        let mut accounts = self.accounts();
        accounts.usernames = usernames;
        accounts.directs = directs;
        Ok(())
    }

    async fn open_direct(&self, me: &str, other: &str) -> Result<String> {
        let channel: Channel = self
            .call(
                reqwest::Method::POST,
                "/channels/direct",
                Some(json!([me, other])),
            )
            .await?;
        Ok(channel.id)
    }

    /// Open the WebSocket and wait for the server to accept the token.
    async fn open_socket(&self) -> Result<Socket> {
        let mut request = self
            .websocket
            .as_str()
            .into_client_request()
            .context("bad Mattermost WebSocket address")?;
        request.headers_mut().insert(
            "Authorization",
            format!("Bearer {}", self.token)
                .parse()
                .context("the Mattermost token is not a valid header")?,
        );
        let (mut socket, _) = tokio_tungstenite::connect_async_tls_with_config(
            request,
            None,
            false,
            Some(Connector::Rustls(Arc::clone(&self.tls))),
        )
        .await
        .context("cannot open the Mattermost WebSocket")?;
        // The server says hello once it has accepted the token.
        tokio::time::timeout(HELLO_TIMEOUT, async {
            loop {
                match next_event(&mut socket).await? {
                    Event { event, .. } if event == "hello" => return Ok::<(), anyhow::Error>(()),
                    _ => {}
                }
            }
        })
        .await
        .context("the Mattermost WebSocket did not accept the bot token")??;
        Ok(socket)
    }

    /// Connect, and return what was posted to the configured users' direct
    /// channels since the last connection.
    async fn connect(&self, receiving: &mut Receiving) -> Result<Vec<Inbound>> {
        // Taken before connecting: a post the server stamps while the
        // socket is being opened is then later than this, so a reconnect
        // fetches it rather than skipping it.
        let connecting = chrono::Utc::now().timestamp_millis();
        self.look_up_accounts().await?;
        let socket = self.open_socket().await?;
        let mut missed = Vec::new();
        match receiving.since {
            None => receiving.since = Some(connecting),
            Some(since) => {
                let channels: Vec<String> = self.accounts().directs.values().cloned().collect();
                let mut posts = Vec::new();
                for channel in channels {
                    let list: PostList = self
                        .call(
                            reqwest::Method::GET,
                            &format!("/channels/{channel}/posts?since={since}"),
                            None,
                        )
                        .await?;
                    posts.extend(
                        list.posts
                            .into_values()
                            .filter(|post| post.create_at > since),
                    );
                }
                posts.sort_by_key(|post| post.create_at);
                missed.extend(
                    posts
                        .into_iter()
                        .filter_map(|post| self.inbound(receiving, post)),
                );
            }
        }
        receiving.socket = Some(socket);
        Ok(missed)
    }

    /// A post in a direct channel as a message, unless it is the bot's own,
    /// another bot's, a system message, empty, or one already handled.
    fn inbound(&self, receiving: &mut Receiving, post: Post) -> Option<Inbound> {
        receiving.since = receiving.since.max(Some(post.create_at));
        if receiving.seen.contains(&post.id) {
            return None;
        }
        receiving.seen.push_back(post.id.clone());
        if receiving.seen.len() > SEEN_POSTS {
            receiving.seen.pop_front();
        }
        let from_bot = matches!(
            post.props.get("from_bot"),
            Some(Value::String(value)) if value == "true"
        ) || post.props.get("from_bot") == Some(&Value::Bool(true));
        let accounts = self.accounts();
        if !post.kind.is_empty()
            || from_bot
            || accounts.me.as_deref() == Some(post.user_id.as_str())
        {
            return None;
        }
        // The files' details, when the server sent them with the post;
        // otherwise their ids alone, and the daemon finds out what they are.
        let attachments: Vec<Attachment> = match post.metadata.files.is_empty() {
            false => post
                .metadata
                .files
                .into_iter()
                .map(|file| Attachment {
                    id: file.id,
                    name: match file.name.is_empty() {
                        true => "file".into(),
                        false => file.name,
                    },
                    mime: file.mime_type.filter(|mime| !mime.is_empty()),
                    size: file.size,
                })
                .collect(),
            true => post
                .file_ids
                .into_iter()
                .map(|id| Attachment {
                    id,
                    name: "file".into(),
                    mime: None,
                    size: None,
                })
                .collect(),
        };
        if post.message.trim().is_empty() && attachments.is_empty() {
            return None;
        }
        let sender = match accounts.usernames.get(&post.user_id) {
            Some(username) => username.clone(),
            None => format!("id:{}", post.user_id),
        };
        let chat = match post.root_id.is_empty() {
            true => post.channel_id,
            // A post in a thread is answered in the thread.
            false => format!("{}/{}", post.channel_id, post.root_id),
        };
        Some(Inbound {
            service: Service::Mattermost,
            sender,
            chat,
            text: match post.message.trim().is_empty() {
                true => String::new(),
                false => post.message,
            },
            attachments,
        })
    }
}

#[async_trait]
impl Transport for Mattermost {
    fn service(&self) -> Service {
        Service::Mattermost
    }

    async fn receive(&self) -> Result<Vec<Inbound>> {
        let mut receiving = self.receiving.lock().await;
        let mut socket = match receiving.socket.take() {
            Some(socket) => socket,
            None => {
                let missed = self.connect(&mut receiving).await?;
                if !missed.is_empty() {
                    return Ok(missed);
                }
                receiving.socket.take().expect("connect opened a socket")
            }
        };
        loop {
            let event = match next_event(&mut socket).await {
                Ok(event) => event,
                // The socket is dropped; the next receive reconnects.
                Err(error) => return Err(error),
            };
            if let Some(post) = event.direct_post()
                && let Some(inbound) = self.inbound(&mut receiving, post)
            {
                receiving.socket = Some(socket);
                return Ok(vec![inbound]);
            }
        }
    }

    async fn send(&self, chat: &str, text: &str) -> Result<()> {
        let (channel, root) = chat.split_once('/').unwrap_or((chat, ""));
        for piece in chunks(text, MAX_MESSAGE_CHARS)? {
            let _post: Value = self
                .call(
                    reqwest::Method::POST,
                    "/posts",
                    Some(json!({"channel_id": channel, "root_id": root, "message": piece})),
                )
                .await?;
        }
        Ok(())
    }

    async fn direct_chat(&self, username: &str) -> Result<String> {
        if let Some(channel) = self.accounts().directs.get(username).cloned() {
            return Ok(channel);
        }
        let me = self.me().await?;
        let user: User = self
            .call(
                reqwest::Method::GET,
                &format!("/users/username/{username}"),
                None,
            )
            .await?;
        let channel = self.open_direct(&me, &user.id).await?;
        let mut accounts = self.accounts();
        accounts.usernames.insert(user.id, user.username);
        accounts
            .directs
            .insert(username.to_owned(), channel.clone());
        Ok(channel)
    }

    async fn fetch(&self, attachment: &Attachment, limit: u64) -> Result<Vec<u8>> {
        let path = format!("/files/{}", attachment.id);
        let mut response = self
            .http
            .get(format!("{}{path}", self.api))
            .bearer_auth(&self.token)
            .send()
            .await
            .with_context(|| format!("Mattermost GET {path} failed"))?;
        let status = response.status();
        if !status.is_success() {
            bail!("Mattermost GET {path} was refused ({status})");
        }
        crate::gateway::read_bounded(&mut response, limit).await
    }

    async fn post(&self, chat: &str, text: &str) -> Result<Option<String>> {
        let (channel, root) = chat.split_once('/').unwrap_or((chat, ""));
        let post: Value = self
            .call(
                reqwest::Method::POST,
                "/posts",
                Some(json!({"channel_id": channel, "root_id": root, "message": text})),
            )
            .await?;
        let id = post["id"]
            .as_str()
            .context("Mattermost returned a post without an id")?;
        Ok(Some(id.to_owned()))
    }

    async fn edit(&self, _chat: &str, id: &str, text: &str) -> Result<()> {
        let _post: Value = self
            .call(
                reqwest::Method::PUT,
                &format!("/posts/{id}/patch"),
                Some(json!({"message": text})),
            )
            .await?;
        Ok(())
    }

    async fn send_file(&self, chat: &str, file: &crate::media::OutgoingFile) -> Result<()> {
        let (channel, root) = chat.split_once('/').unwrap_or((chat, ""));
        // Upload, then post with it: Mattermost previews images, video and
        // audio inline and offers anything else to download.
        let part = reqwest::multipart::Part::bytes(file.bytes.clone())
            .file_name(file.name.clone())
            .mime_str(&file.mime)?;
        let form = reqwest::multipart::Form::new()
            .text("channel_id", channel.to_owned())
            .part("files", part);
        let response = self
            .http
            .post(format!("{}/files", self.api))
            .bearer_auth(&self.token)
            .multipart(form)
            .send()
            .await
            .context("Mattermost POST /files failed")?;
        let status = response.status();
        if !status.is_success() {
            bail!("Mattermost POST /files was refused ({status})");
        }
        let uploaded: Value = response
            .json()
            .await
            .context("Mattermost POST /files sent an unreadable reply")?;
        let id = uploaded["file_infos"][0]["id"]
            .as_str()
            .context("Mattermost stored the file but returned no id")?
            .to_owned();
        let _post: Value = self
            .call(
                reqwest::Method::POST,
                "/posts",
                Some(json!({
                    "channel_id": channel,
                    "root_id": root,
                    "message": file.caption.clone().unwrap_or_default(),
                    "file_ids": [id],
                })),
            )
            .await?;
        Ok(())
    }

    async fn delete(&self, _chat: &str, id: &str) -> Result<()> {
        let _status: Value = self
            .call(reqwest::Method::DELETE, &format!("/posts/{id}"), None)
            .await?;
        Ok(())
    }

    async fn typing(&self, chat: &str) -> Result<()> {
        let (channel, root) = chat.split_once('/').unwrap_or((chat, ""));
        let me = self.me().await?;
        let _status: Value = self
            .call(
                reqwest::Method::POST,
                &format!("/users/{me}/typing"),
                Some(json!({"channel_id": channel, "parent_id": root})),
            )
            .await?;
        Ok(())
    }
}

/// The next event from the server, pinging it when it goes quiet.
async fn next_event(socket: &mut Socket) -> Result<Event> {
    let mut pinged = false;
    loop {
        let message = match tokio::time::timeout(QUIET, socket.next()).await {
            Ok(Some(message)) => message.context("the Mattermost WebSocket failed")?,
            Ok(None) => bail!("the Mattermost server closed the WebSocket"),
            Err(_) if !pinged => {
                socket
                    .send(Message::Ping(Default::default()))
                    .await
                    .context("cannot ping the Mattermost server")?;
                pinged = true;
                continue;
            }
            Err(_) => bail!("the Mattermost server stopped answering"),
        };
        pinged = false;
        match message {
            // Replies to the client's own actions have no `event`.
            Message::Text(text) => {
                if let Ok(event) = serde_json::from_str::<Event>(&text) {
                    return Ok(event);
                }
            }
            Message::Close(_) => bail!("the Mattermost server closed the WebSocket"),
            _ => {}
        }
    }
}

#[derive(Deserialize)]
struct Event {
    event: String,
    #[serde(default)]
    data: Value,
}

impl Event {
    /// The post, if this is a new post in a direct channel.
    fn direct_post(&self) -> Option<Post> {
        if self.event != "posted" || self.data.get("channel_type")?.as_str()? != "D" {
            return None;
        }
        // The post is JSON inside a string.
        serde_json::from_str(self.data.get("post")?.as_str()?).ok()
    }
}

#[derive(Deserialize)]
struct Post {
    id: String,
    #[serde(default)]
    create_at: i64,
    user_id: String,
    channel_id: String,
    #[serde(default)]
    root_id: String,
    #[serde(default)]
    message: String,
    /// Empty for a person's post; `system_...` for the server's own.
    #[serde(default, rename = "type")]
    kind: String,
    #[serde(default)]
    props: serde_json::Map<String, Value>,
    #[serde(default)]
    file_ids: Vec<String>,
    #[serde(default)]
    metadata: PostMetadata,
}

#[derive(Default, Deserialize)]
struct PostMetadata {
    #[serde(default)]
    files: Vec<FileInfo>,
}

#[derive(Deserialize)]
struct FileInfo {
    id: String,
    #[serde(default)]
    name: String,
    mime_type: Option<String>,
    size: Option<u64>,
}

#[derive(Deserialize)]
struct PostList {
    #[serde(default)]
    posts: HashMap<String, Post>,
}

#[derive(Deserialize)]
struct User {
    id: String,
    username: String,
}

#[derive(Deserialize)]
struct Channel {
    id: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn posted(channel_type: &str, post: Value) -> Event {
        serde_json::from_value(json!({
            "event": "posted",
            "data": {"channel_type": channel_type, "post": post.to_string()},
        }))
        .unwrap()
    }

    #[test]
    fn only_people_s_posts_in_direct_channels_are_messages() {
        let transport = Mattermost::new("http://chat.example", "t", None, vec![]).unwrap();
        {
            let mut accounts = transport.accounts();
            accounts.me = Some("bot".into());
            accounts.usernames.insert("u1".into(), "rich".into());
        }
        let mut receiving = Receiving::default();
        let post = |id: &str, user: &str, extra: Value| {
            let mut post = json!({
                "id": id, "create_at": 10, "user_id": user, "channel_id": "dm",
                "root_id": "", "message": "hello", "type": "",
            });
            post.as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            post
        };
        let mut messages = Vec::new();
        for event in [
            posted("D", post("1", "u1", json!({}))),
            // A channel, a group, the bot itself, another bot, the server,
            // an empty post, and the first post again.
            posted("O", post("2", "u1", json!({}))),
            posted("G", post("3", "u1", json!({}))),
            posted("D", post("4", "bot", json!({}))),
            posted("D", post("5", "u2", json!({"props": {"from_bot": "true"}}))),
            posted("D", post("6", "u1", json!({"type": "system_join_channel"}))),
            posted("D", post("7", "u1", json!({"message": "  "}))),
            posted("D", post("1", "u1", json!({}))),
            // A stranger, and a reply in a thread.
            posted("D", post("8", "u9", json!({"create_at": 30}))),
            posted(
                "D",
                post("9", "u1", json!({"root_id": "r1", "create_at": 20})),
            ),
            // Files without text, and without their details.
            posted(
                "D",
                post("10", "u1", json!({"message": "", "file_ids": ["f1", "f2"]})),
            ),
        ] {
            if let Some(post) = event.direct_post() {
                messages.extend(transport.inbound(&mut receiving, post));
            }
        }
        let inbound =
            |sender: &str, chat: &str| Inbound::text(Service::Mattermost, sender, chat, "hello");
        let files = messages.pop().unwrap();
        assert_eq!(files.text, "");
        let ids: Vec<&str> = files
            .attachments
            .iter()
            .map(|file| file.id.as_str())
            .collect();
        assert_eq!(ids, ["f1", "f2"]);
        assert!(files.attachments.iter().all(Attachment::may_be_image));
        assert_eq!(
            messages,
            [
                inbound("rich", "dm"),
                inbound("id:u9", "dm"),
                inbound("rich", "dm/r1")
            ]
        );
        // The newest post time, not the last one's.
        assert_eq!(receiving.since, Some(30));
        let other: Event = serde_json::from_value(json!({"event": "typing", "data": {}})).unwrap();
        assert!(other.direct_post().is_none());
    }

    #[test]
    fn the_websocket_address_follows_the_server_s() {
        let transport = Mattermost::new("https://chat.example/mm/", "t", None, vec![]).unwrap();
        assert_eq!(transport.api, "https://chat.example/mm/api/v4");
        assert_eq!(
            transport.websocket,
            "wss://chat.example/mm/api/v4/websocket"
        );
        assert!(Mattermost::new("chat.example", "t", None, vec![]).is_err());
    }

    #[test]
    fn a_missing_token_is_reported_by_variable_name_only() {
        let config = crate::config::Mattermost {
            url: "https://chat.example".into(),
            token_env: "XSHELL_GATEWAY_TEST_UNSET_MM_TOKEN".into(),
            ca_file: None,
        };
        let error = Mattermost::from_config(&config, vec![]).err().unwrap();
        assert!(
            error
                .to_string()
                .contains("XSHELL_GATEWAY_TEST_UNSET_MM_TOKEN")
        );
    }
}
