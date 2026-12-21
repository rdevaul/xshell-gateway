//! The Telegram Bot API, as a [`Transport`].
//!
//! Long polling only: the gateway opens no listening port. Only private
//! chats are handled; a message in a group is ignored, because a group
//! would mix several people into one user's memory.
//!
//! A photo, or a file sent as a document, comes with the message as an
//! [`Attachment`]; its caption is the message's text. The photos of an
//! album arrive as separate messages, and those that arrive together are
//! put back into one.
//!
//! The bot token is part of every request URL, so errors are reported
//! without their URL.

use crate::gateway::{Attachment, Inbound, Service, Transport, chunks};
use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use serde::Deserialize;
use serde_json::json;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::Duration;

/// Telegram's limit on one message.
const MAX_MESSAGE_CHARS: usize = 4096;
/// How long Telegram holds a `getUpdates` request open.
const POLL_SECONDS: u64 = 25;

pub struct Telegram {
    client: reqwest::Client,
    /// `API/botTOKEN`, for methods.
    base: String,
    /// `API/file/botTOKEN`, for downloading files.
    files: String,
    /// The next update to ask for: one past the last update seen.
    offset: AtomicI64,
}

impl Telegram {
    /// A client for the bot whose token is in the environment variable
    /// `token_env`.
    pub fn from_env(token_env: &str) -> Result<Self> {
        let token = std::env::var(token_env)
            .ok()
            .filter(|token| !token.is_empty())
            .with_context(|| format!("the bot token variable {token_env} is not set"))?;
        Self::new("https://api.telegram.org", &token)
    }

    /// `api` is the service's base URL; tests point it at a local server.
    pub fn new(api: &str, token: &str) -> Result<Self> {
        let client = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(15))
            .timeout(Duration::from_secs(POLL_SECONDS + 15))
            .build()
            .context("cannot build the HTTP client")?;
        let api = api.trim_end_matches('/');
        Ok(Self {
            client,
            base: format!("{api}/bot{token}"),
            files: format!("{api}/file/bot{token}"),
            offset: AtomicI64::new(0),
        })
    }

    async fn call<R: for<'de> Deserialize<'de>>(
        &self,
        method: &str,
        body: serde_json::Value,
    ) -> Result<R> {
        let response = self
            .client
            .post(format!("{}/{method}", self.base))
            .json(&body)
            .send()
            .await
            // The URL holds the token; never let it into an error.
            .map_err(reqwest::Error::without_url)
            .with_context(|| format!("Telegram {method} failed"))?;
        let reply: Reply<R> = response
            .json()
            .await
            .map_err(reqwest::Error::without_url)
            .with_context(|| format!("Telegram {method} sent an unreadable reply"))?;
        match reply {
            Reply {
                ok: true,
                result: Some(result),
                ..
            } => Ok(result),
            Reply { description, .. } => bail!(
                "Telegram {method} was refused: {}",
                description.unwrap_or_else(|| "no reason given".into())
            ),
        }
    }
}

impl Telegram {
    /// A method that uploads a file: multipart, with the file as `field`.
    async fn upload<R: for<'de> Deserialize<'de>>(
        &self,
        method: &str,
        chat: i64,
        field: &str,
        file: &crate::media::OutgoingFile,
    ) -> Result<R> {
        let part = reqwest::multipart::Part::bytes(file.bytes.clone())
            .file_name(file.name.clone())
            .mime_str(&file.mime)?;
        let mut form = reqwest::multipart::Form::new()
            .text("chat_id", chat.to_string())
            .part(field.to_owned(), part);
        if let Some(caption) = &file.caption {
            form = form.text("caption", caption.clone());
        }
        let response = self
            .client
            .post(format!("{}/{method}", self.base))
            .multipart(form)
            .send()
            .await
            // The URL holds the token; never let it into an error.
            .map_err(reqwest::Error::without_url)
            .with_context(|| format!("Telegram {method} failed"))?;
        let reply: Reply<R> = response
            .json()
            .await
            .map_err(reqwest::Error::without_url)
            .with_context(|| format!("Telegram {method} sent an unreadable reply"))?;
        match reply {
            Reply {
                ok: true,
                result: Some(result),
                ..
            } => Ok(result),
            Reply { description, .. } => bail!(
                "Telegram {method} was refused: {}",
                description.unwrap_or_else(|| "no reason given".into())
            ),
        }
    }
}

/// The Bot API's limit for a photo; a larger image goes as a document.
const MAX_PHOTO_BYTES: usize = 10 * 1024 * 1024;

#[async_trait]
impl Transport for Telegram {
    fn service(&self) -> Service {
        Service::Telegram
    }

    async fn receive(&self) -> Result<Vec<Inbound>> {
        let updates: Vec<Update> = self
            .call(
                "getUpdates",
                json!({
                    "offset": self.offset.load(Ordering::Acquire),
                    "timeout": POLL_SECONDS,
                    "allowed_updates": ["message"],
                }),
            )
            .await?;
        for update in &updates {
            // Acknowledge every update, handled or not, so none repeats.
            self.offset
                .fetch_max(update.update_id + 1, Ordering::AcqRel);
        }
        Ok(messages(updates))
    }

    async fn fetch(&self, attachment: &Attachment, limit: u64) -> Result<Vec<u8>> {
        let file: File = self
            .call("getFile", json!({"file_id": attachment.id}))
            .await?;
        if file.file_size.is_some_and(|size| size > limit) {
            bail!("the file is larger than {limit} bytes");
        }
        let path = file
            .file_path
            .context("Telegram gave no path to download the file from")?;
        let mut response = self
            .client
            .get(format!("{}/{path}", self.files))
            .send()
            .await
            .map_err(reqwest::Error::without_url)
            .context("cannot download the file from Telegram")?
            .error_for_status()
            .map_err(reqwest::Error::without_url)
            .context("Telegram refused the file download")?;
        crate::gateway::read_bounded(&mut response, limit).await
    }

    async fn send(&self, chat: &str, text: &str) -> Result<()> {
        let chat: i64 = chat
            .parse()
            .with_context(|| format!("{chat:?} is not a Telegram chat id"))?;
        // Markdown, as the agent writes it, rendered with Telegram's HTML.
        for message in crate::telegram_html::messages(text, MAX_MESSAGE_CHARS) {
            let sent: Result<serde_json::Value> = self
                .call(
                    "sendMessage",
                    json!({"chat_id": chat, "text": message.html, "parse_mode": "HTML"}),
                )
                .await;
            if let Err(error) = sent {
                // Telegram refused the markup: send the text as written, so
                // nothing is lost.
                eprintln!(
                    "gateway: Telegram refused a formatted message, sending it plain: {error:#}"
                );
                for piece in chunks(&message.plain, MAX_MESSAGE_CHARS)? {
                    let _sent: serde_json::Value = self
                        .call("sendMessage", json!({"chat_id": chat, "text": piece}))
                        .await?;
                }
            }
        }
        Ok(())
    }

    async fn post(&self, chat: &str, text: &str) -> Result<Option<String>> {
        let sent: serde_json::Value = self
            .call(
                "sendMessage",
                json!({"chat_id": chat.parse::<i64>()?, "text": text}),
            )
            .await?;
        let id = sent["message_id"]
            .as_i64()
            .context("Telegram returned a message without an id")?;
        Ok(Some(id.to_string()))
    }

    async fn edit(&self, chat: &str, id: &str, text: &str) -> Result<()> {
        let _edited: serde_json::Value = self
            .call(
                "editMessageText",
                json!({"chat_id": chat.parse::<i64>()?, "message_id": id.parse::<i64>()?, "text": text}),
            )
            .await?;
        Ok(())
    }

    async fn delete(&self, chat: &str, id: &str) -> Result<()> {
        let _deleted: bool = self
            .call(
                "deleteMessage",
                json!({"chat_id": chat.parse::<i64>()?, "message_id": id.parse::<i64>()?}),
            )
            .await?;
        Ok(())
    }

    async fn send_file(&self, chat: &str, file: &crate::media::OutgoingFile) -> Result<()> {
        use crate::media::Kind;
        let chat: i64 = chat
            .parse()
            .with_context(|| format!("{chat:?} is not a Telegram chat id"))?;
        let (method, field) = match file.kind {
            Kind::Image if file.bytes.len() <= MAX_PHOTO_BYTES => ("sendPhoto", "photo"),
            Kind::Animation => ("sendAnimation", "animation"),
            Kind::Video if file.mime == "video/mp4" => ("sendVideo", "video"),
            Kind::Audio if matches!(file.mime.as_str(), "audio/mpeg" | "audio/mp4") => {
                ("sendAudio", "audio")
            }
            Kind::Voice => ("sendVoice", "voice"),
            _ => ("sendDocument", "document"),
        };
        let sent: Result<serde_json::Value> = self.upload(method, chat, field, file).await;
        match sent {
            Ok(_) => Ok(()),
            // Telegram refuses some media it cannot process as that kind;
            // as a document it still arrives.
            Err(error) if method != "sendDocument" => {
                eprintln!("gateway: {error:#}; sending {} as a document", file.name);
                let _sent: serde_json::Value =
                    self.upload("sendDocument", chat, "document", file).await?;
                Ok(())
            }
            Err(error) => Err(error),
        }
    }

    async fn typing(&self, chat: &str) -> Result<()> {
        let _sent: bool = self
            .call(
                "sendChatAction",
                json!({"chat_id": chat.parse::<i64>()?, "action": "typing"}),
            )
            .await?;
        Ok(())
    }
}

#[derive(Deserialize)]
struct Reply<R> {
    ok: bool,
    result: Option<R>,
    description: Option<String>,
}

#[derive(Deserialize)]
struct Update {
    update_id: i64,
    message: Option<Message>,
}

/// The messages in `updates`, with the photos of an album that arrived
/// together as one message.
fn messages(updates: Vec<Update>) -> Vec<Inbound> {
    let mut messages: Vec<(Option<String>, Inbound)> = Vec::new();
    for message in updates.into_iter().filter_map(|update| update.message) {
        let group = message.media_group_id.clone();
        let Some(inbound) = message.into_inbound() else {
            continue;
        };
        if let Some((Some(previous), album)) = messages.last_mut()
            && group.as_ref() == Some(previous)
            && album.chat == inbound.chat
        {
            if album.text.is_empty() {
                album.text = inbound.text;
            }
            album.attachments.extend(inbound.attachments);
            continue;
        }
        messages.push((group, inbound));
    }
    messages.into_iter().map(|(_, inbound)| inbound).collect()
}

#[derive(Deserialize)]
struct Message {
    from: Option<Account>,
    chat: Chat,
    text: Option<String>,
    /// A photo's or a document's text.
    caption: Option<String>,
    /// The sizes a photo is offered in, smallest first.
    #[serde(default)]
    photo: Vec<PhotoSize>,
    document: Option<Document>,
    /// The album a photo belongs to.
    media_group_id: Option<String>,
}

#[derive(Deserialize)]
struct PhotoSize {
    file_id: String,
    file_size: Option<u64>,
}

#[derive(Deserialize)]
struct Document {
    file_id: String,
    file_name: Option<String>,
    mime_type: Option<String>,
    file_size: Option<u64>,
}

#[derive(Deserialize)]
struct File {
    file_path: Option<String>,
    file_size: Option<u64>,
}

#[derive(Deserialize)]
struct Account {
    id: i64,
}

#[derive(Deserialize)]
struct Chat {
    id: i64,
    #[serde(rename = "type")]
    kind: String,
}

impl Message {
    /// A message from a person in a private chat with text, a photo or a
    /// file; anything else is not handled.
    fn into_inbound(self) -> Option<Inbound> {
        if self.chat.kind != "private" {
            return None;
        }
        let mut attachments = Vec::new();
        // The largest size the gateway would pass on, else the smallest.
        let photo = self
            .photo
            .iter()
            .rev()
            .find(|size| {
                size.file_size
                    .is_none_or(|bytes| bytes <= crate::gateway::MAX_IMAGE_BYTES)
            })
            .or(self.photo.first());
        if let Some(photo) = photo {
            attachments.push(Attachment {
                id: photo.file_id.clone(),
                name: "photo.jpg".into(),
                mime: Some("image/jpeg".into()),
                size: photo.file_size,
            });
        }
        if let Some(document) = self.document {
            attachments.push(Attachment {
                id: document.file_id,
                name: document.file_name.unwrap_or_else(|| "file".into()),
                mime: document.mime_type,
                size: document.file_size,
            });
        }
        let text = self
            .text
            .or(self.caption)
            .filter(|text| !text.trim().is_empty())
            .unwrap_or_default();
        if text.is_empty() && attachments.is_empty() {
            return None;
        }
        Some(Inbound {
            service: Service::Telegram,
            sender: self.from?.id.to_string(),
            chat: self.chat.id.to_string(),
            text,
            attachments,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn updates(source: serde_json::Value) -> Vec<Inbound> {
        messages(serde_json::from_value::<Vec<Update>>(source).unwrap())
    }

    #[test]
    fn only_text_from_a_person_in_a_private_chat_is_a_message() {
        let messages = updates(json!([
            {"update_id": 1, "message": {
                "message_id": 5, "from": {"id": 42, "is_bot": false},
                "chat": {"id": 42, "type": "private"}, "text": "hello"}},
            // A group chat, a sticker with no text, and a channel post with
            // no sender.
            {"update_id": 2, "message": {
                "from": {"id": 42}, "chat": {"id": -100, "type": "group"}, "text": "hi all"}},
            {"update_id": 3, "message": {
                "from": {"id": 42}, "chat": {"id": 42, "type": "private"},
                "sticker": {"file_id": "s"}}},
            {"update_id": 4, "message": {
                "chat": {"id": 42, "type": "private"}, "text": "anonymous"}},
            {"update_id": 5},
        ]));
        assert_eq!(
            messages,
            [Inbound::text(Service::Telegram, "42", "42", "hello")]
        );
    }

    #[test]
    fn photos_and_files_come_with_the_message_and_an_album_is_one_message() {
        let private = json!({"id": 42, "type": "private"});
        let messages = updates(json!([
            // A photo with a caption: the largest size within the limit.
            {"update_id": 1, "message": {"from": {"id": 42}, "chat": private,
                "caption": "what is this?",
                "photo": [
                    {"file_id": "small", "file_size": 1000},
                    {"file_id": "large", "file_size": 90000},
                    {"file_id": "huge", "file_size": 999_000_000_u64}]}},
            // An album of two, the caption on the second.
            {"update_id": 2, "message": {"from": {"id": 42}, "chat": private,
                "media_group_id": "g", "photo": [{"file_id": "a1"}]}},
            {"update_id": 3, "message": {"from": {"id": 42}, "chat": private,
                "media_group_id": "g", "caption": "both",
                "photo": [{"file_id": "a2"}]}},
            // A file, without a caption.
            {"update_id": 4, "message": {"from": {"id": 42}, "chat": private,
                "document": {"file_id": "d", "file_name": "plan.pdf",
                    "mime_type": "application/pdf", "file_size": 5}}},
        ]));
        let ids = |message: &Inbound| -> Vec<String> {
            message
                .attachments
                .iter()
                .map(|file| file.id.clone())
                .collect()
        };
        assert_eq!(messages.len(), 3);
        assert_eq!(messages[0].text, "what is this?");
        assert_eq!(ids(&messages[0]), ["large"]);
        assert_eq!(
            messages[0].attachments[0].mime.as_deref(),
            Some("image/jpeg")
        );
        assert_eq!(messages[1].text, "both");
        assert_eq!(ids(&messages[1]), ["a1", "a2"]);
        assert_eq!(messages[2].text, "");
        assert_eq!(messages[2].attachments[0].name, "plan.pdf");
        assert!(!messages[2].attachments[0].may_be_image());
    }

    #[test]
    fn a_missing_token_is_reported_by_variable_name_only() {
        let error = Telegram::from_env("XSHELL_GATEWAY_TEST_UNSET_TOKEN")
            .err()
            .unwrap();
        assert!(
            error
                .to_string()
                .contains("XSHELL_GATEWAY_TEST_UNSET_TOKEN")
        );
    }
}
