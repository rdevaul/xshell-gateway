//! The Mattermost transport against a fake server: HTTPS and a WebSocket on
//! one port, with a certificate from a test authority
//! (`tests/fixtures/tls/`), as a server inside an organization would have.

use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::mpsc;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::protocol::Role;
use xshell_gateway::gateway::{Attachment, Inbound, Service, Transport};
use xshell_gateway::mattermost::Mattermost;

use futures_util::{SinkExt, StreamExt};

const TOKEN: &str = "secret-token";
const WAIT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone)]
struct Request {
    method: String,
    path: String,
    authorization: String,
    body: Value,
}

enum Push {
    Event(Value),
    Close,
}

#[derive(Default)]
struct State {
    requests: Vec<Request>,
    /// What `GET /channels/ID/posts` returns, by channel.
    posts: HashMap<String, Vec<Value>>,
    connections: usize,
}

struct Server {
    port: u16,
    state: Arc<Mutex<State>>,
    push: mpsc::UnboundedSender<Push>,
}

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/tls")
        .join(name)
}

async fn start_server() -> Server {
    let certificates: Vec<CertificateDer<'static>> =
        CertificateDer::pem_file_iter(fixture("server.pem"))
            .unwrap()
            .map(Result::unwrap)
            .collect();
    let key = PrivateKeyDer::from_pem_file(fixture("server.key")).unwrap();
    let config = rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_no_client_auth()
    .with_single_cert(certificates, key)
    .unwrap();
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let state = Arc::new(Mutex::new(State::default()));
    let (push, pushed) = mpsc::unbounded_channel();
    let pushed = Arc::new(tokio::sync::Mutex::new(pushed));
    let shared = Arc::clone(&state);
    tokio::spawn(async move {
        loop {
            let (socket, _) = listener.accept().await.unwrap();
            let acceptor = acceptor.clone();
            let state = Arc::clone(&shared);
            let pushed = Arc::clone(&pushed);
            tokio::spawn(async move {
                // A client that does not trust the certificate gives up here.
                if let Ok(stream) = acceptor.accept(socket).await {
                    serve(stream, state, pushed).await;
                }
            });
        }
    });
    Server { port, state, push }
}

async fn serve<S: AsyncRead + AsyncWrite + Unpin>(
    mut stream: S,
    state: Arc<Mutex<State>>,
    pushed: Arc<tokio::sync::Mutex<mpsc::UnboundedReceiver<Push>>>,
) {
    let mut request = Vec::new();
    let mut buffer = [0_u8; 8192];
    let header_end = loop {
        let count = stream.read(&mut buffer).await.unwrap();
        if count == 0 {
            return;
        }
        request.extend_from_slice(&buffer[..count]);
        if let Some(index) = request.windows(4).position(|bytes| bytes == b"\r\n\r\n") {
            break index + 4;
        }
    };
    let head = String::from_utf8_lossy(&request[..header_end]).into_owned();
    let mut lines = head.lines();
    let mut first = lines.next().unwrap().split(' ');
    let method = first.next().unwrap().to_owned();
    let path = first.next().unwrap().to_owned();
    let headers: HashMap<String, String> = lines
        .filter_map(|line| line.split_once(':'))
        .map(|(name, value)| (name.trim().to_ascii_lowercase(), value.trim().to_owned()))
        .collect();
    let length: usize = headers
        .get("content-length")
        .and_then(|value| value.parse().ok())
        .unwrap_or(0);
    while request.len() - header_end < length {
        let count = stream.read(&mut buffer).await.unwrap();
        request.extend_from_slice(&buffer[..count]);
    }
    // A multipart upload is kept as text, for the test to look into.
    let multipart = headers
        .get("content-type")
        .is_some_and(|kind| kind.starts_with("multipart/"));
    let body = match multipart {
        true => Value::String(String::from_utf8_lossy(&request[header_end..]).into_owned()),
        false => serde_json::from_slice(&request[header_end..]).unwrap_or(Value::Null),
    };
    let authorization = headers.get("authorization").cloned().unwrap_or_default();
    state.lock().unwrap().requests.push(Request {
        method: method.clone(),
        path: path.clone(),
        authorization: authorization.clone(),
        body: body.clone(),
    });

    if path == "/api/v4/websocket" {
        let key = headers.get("sec-websocket-key").unwrap();
        let accept = tokio_tungstenite::tungstenite::handshake::derive_accept_key(key.as_bytes());
        stream
            .write_all(
                format!(
                    "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\n\
Connection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
                )
                .as_bytes(),
            )
            .await
            .unwrap();
        let mut socket = WebSocketStream::from_raw_socket(stream, Role::Server, None).await;
        if authorization != format!("Bearer {TOKEN}") {
            return;
        }
        state.lock().unwrap().connections += 1;
        let mut pushed = pushed.lock().await;
        socket
            .send(Message::text(
                json!({"event": "hello", "data": {}}).to_string(),
            ))
            .await
            .unwrap();
        loop {
            tokio::select! {
                push = pushed.recv() => match push {
                    Some(Push::Event(event)) => {
                        socket.send(Message::text(event.to_string())).await.unwrap();
                    }
                    Some(Push::Close) | None => {
                        let _ = socket.close(None).await;
                        return;
                    }
                },
                incoming = socket.next() => if incoming.is_none() { return },
            }
        }
    }

    // A file's contents, for the bot only.
    if let Some(id) = path.strip_prefix("/api/v4/files/")
        && authorization == format!("Bearer {TOKEN}")
    {
        let body = format!("contents of {id}");
        // A file whose id starts with `unsized` comes without its length,
        // so only reading it shows how large it is.
        let length = match id.starts_with("unsized") {
            true => String::new(),
            false => format!("Content-Length: {}\r\n", body.len()),
        };
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: image/png\r\n{length}\
Connection: close\r\n\r\n{body}"
        );
        stream.write_all(response.as_bytes()).await.unwrap();
        let _ = stream.shutdown().await;
        return;
    }

    let (status, reply) = if authorization != format!("Bearer {TOKEN}") {
        (
            "401 Unauthorized",
            json!({"message": "Invalid or expired session"}),
        )
    } else {
        route(&method, &path, &body, &state)
    };
    let reply = reply.to_string();
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\
Connection: close\r\n\r\n{reply}",
        reply.len()
    );
    stream.write_all(response.as_bytes()).await.unwrap();
    let _ = stream.shutdown().await;
}

fn route(method: &str, path: &str, body: &Value, state: &Mutex<State>) -> (&'static str, Value) {
    let users = [("u-rich", "rich"), ("u-pat", "pat")];
    let ok = "200 OK";
    match (method, path) {
        ("GET", "/api/v4/users/me") => (ok, json!({"id": "bot1", "username": "sybil"})),
        ("POST", "/api/v4/users/usernames") => {
            let wanted: Vec<String> = serde_json::from_value(body.clone()).unwrap();
            let found: Vec<Value> = users
                .iter()
                .filter(|(_, name)| wanted.iter().any(|w| w == name))
                .map(|(id, name)| json!({"id": id, "username": name}))
                .collect();
            (ok, Value::Array(found))
        }
        ("POST", "/api/v4/channels/direct") => {
            let other = body[1].as_str().unwrap();
            (ok, json!({"id": format!("dm-{other}"), "type": "D"}))
        }
        ("POST", "/api/v4/posts") => (ok, json!({"id": "new-post"})),
        ("POST", "/api/v4/files") => (ok, json!({"file_infos": [{"id": "uploaded1"}]})),
        ("POST", "/api/v4/users/bot1/typing") => (ok, json!({"status": "OK"})),
        ("PUT", "/api/v4/posts/new-post/patch") => (ok, json!({"id": "new-post"})),
        ("DELETE", "/api/v4/posts/new-post") => (ok, json!({"status": "OK"})),
        _ if method == "GET" && path.starts_with("/api/v4/channels/") => {
            let channel = path
                .trim_start_matches("/api/v4/channels/")
                .split('/')
                .next()
                .unwrap();
            let posts: serde_json::Map<String, Value> = state
                .lock()
                .unwrap()
                .posts
                .get(channel)
                .into_iter()
                .flatten()
                .map(|post| (post["id"].as_str().unwrap().to_owned(), post.clone()))
                .collect();
            let order: Vec<Value> = posts.keys().cloned().map(Value::String).collect();
            (ok, json!({"order": order, "posts": posts}))
        }
        _ => ("404 Not Found", json!({"message": "no such route"})),
    }
}

fn post(id: &str, user: &str, channel: &str, message: &str, create_at: i64) -> Value {
    json!({
        "id": id, "create_at": create_at, "user_id": user, "channel_id": channel,
        "root_id": "", "message": message, "type": "", "props": {},
    })
}

fn posted(channel_type: &str, post: Value) -> Push {
    Push::Event(json!({
        "event": "posted",
        "data": {"channel_type": channel_type, "post": post.to_string(), "sender_name": "@x"},
        "seq": 1,
    }))
}

/// Receive from `transport` as the gateway does, forwarding messages and
/// errors.
fn receive_forever(
    transport: Arc<Mattermost>,
) -> (
    mpsc::UnboundedReceiver<Inbound>,
    mpsc::UnboundedReceiver<String>,
) {
    let (messages, received) = mpsc::unbounded_channel();
    let (errors, failed) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        loop {
            match transport.receive().await {
                Ok(batch) => batch.into_iter().for_each(|message| {
                    let _ = messages.send(message);
                }),
                Err(error) => {
                    let _ = errors.send(format!("{error:#}"));
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            }
        }
    });
    (received, failed)
}

#[track_caller]
fn next(received: &mut mpsc::UnboundedReceiver<Inbound>) -> impl Future<Output = Inbound> + '_ {
    // Reported at the caller's line, which says which message is missing.
    let caller = std::panic::Location::caller();
    async move {
        tokio::time::timeout(WAIT, received.recv())
            .await
            .unwrap_or_else(|_| panic!("no message by {caller}"))
            .unwrap()
    }
}

async fn until(what: &str, condition: impl Fn() -> bool) {
    tokio::time::timeout(WAIT, async {
        while !condition() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for {what}"));
}

#[tokio::test(flavor = "multi_thread")]
async fn direct_messages_arrive_answers_go_out_and_a_reconnect_misses_nothing() {
    let server = start_server().await;
    let url = format!("https://localhost:{}", server.port);
    let transport = Arc::new(
        Mattermost::new(
            &url,
            TOKEN,
            Some(&fixture("ca.pem")),
            vec!["rich".into(), "pat".into(), "ghost".into()],
        )
        .unwrap(),
    );
    assert_eq!(transport.service(), Service::Mattermost);
    let (mut received, mut failed) = receive_forever(Arc::clone(&transport));
    let state = Arc::clone(&server.state);
    until("the WebSocket", || state.lock().unwrap().connections == 1).await;

    // Posts that are not a person's direct message are skipped.
    // The transport starts from its own clock once the server says hello,
    // which can be a few milliseconds after this. Date the posts a second
    // ahead so that the post missed during the drop is newer than that start.
    let now = chrono::Utc::now().timestamp_millis() + 1_000;
    for push in [
        posted("D", post("p1", "bot1", "dm-u-rich", "my own answer", now)),
        posted("O", post("p2", "u-rich", "town-square", "hi all", now)),
        posted("D", post("p3", "u-rich", "dm-u-rich", "hello", now + 1)),
        posted("D", post("p4", "u-x", "dm-u-x", "who are you?", now + 2)),
    ] {
        server.push.send(push).unwrap();
    }
    let inbound = |sender: &str, chat: &str, text: &str| Inbound {
        service: Service::Mattermost,
        sender: sender.into(),
        chat: chat.into(),
        text: text.into(),
        attachments: Vec::new(),
    };
    assert_eq!(
        next(&mut received).await,
        inbound("rich", "dm-u-rich", "hello")
    );
    // A stranger's id is no configured user's account.
    assert_eq!(
        next(&mut received).await,
        inbound("id:u-x", "dm-u-x", "who are you?")
    );

    // A long answer in a thread is split, and stays in the thread.
    let long = format!("{}\n{}", "a".repeat(10_000), "b".repeat(10_000));
    transport.send("dm-u-rich/root1", &long).await.unwrap();
    transport.typing("dm-u-rich").await.unwrap();
    // The configured users' direct channels were opened on connecting.
    assert_eq!(transport.direct_chat("pat").await.unwrap(), "dm-u-pat");
    {
        let state = state.lock().unwrap();
        let posts: Vec<&Request> = state
            .requests
            .iter()
            .filter(|request| request.method == "POST" && request.path == "/api/v4/posts")
            .collect();
        assert_eq!(posts.len(), 2);
        assert!(posts.iter().all(|request| {
            request.body["channel_id"] == "dm-u-rich" && request.body["root_id"] == "root1"
        }));
        let text: Vec<&str> = posts
            .iter()
            .map(|request| request.body["message"].as_str().unwrap())
            .collect();
        assert_eq!(text, ["a".repeat(10_000), "b".repeat(10_000)]);
        let typing = state
            .requests
            .iter()
            .find(|request| request.path == "/api/v4/users/bot1/typing")
            .unwrap();
        assert_eq!(typing.body["channel_id"], "dm-u-rich");
        assert!(
            state
                .requests
                .iter()
                .all(|request| request.authorization == format!("Bearer {TOKEN}"))
        );
    }

    // A file is uploaded, then posted with its caption, in the thread.
    let red = std::fs::read(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/red.png"),
    )
    .unwrap();
    transport
        .send_file(
            "dm-u-rich/root1",
            &xshell_gateway::media::OutgoingFile {
                name: "render.png".into(),
                mime: "image/png".into(),
                kind: xshell_gateway::media::Kind::Image,
                bytes: red.clone(),
                caption: Some("The render".into()),
            },
        )
        .await
        .unwrap();
    {
        let state = state.lock().unwrap();
        let upload = state
            .requests
            .iter()
            .find(|request| request.path == "/api/v4/files")
            .unwrap();
        let form = upload.body.as_str().unwrap();
        assert!(
            form.contains("name=\"channel_id\"\r\n\r\ndm-u-rich"),
            "{form}"
        );
        assert!(form.contains("filename=\"render.png\""), "{form}");
        assert!(form.contains("Content-Type: image/png"), "{form}");
        let post = state
            .requests
            .iter()
            .rev()
            .find(|request| request.path == "/api/v4/posts")
            .unwrap();
        assert_eq!(
            post.body,
            json!({"channel_id": "dm-u-rich", "root_id": "root1", "message": "The render",
                "file_ids": ["uploaded1"]})
        );
    }

    // A status message is posted, edited in place and removed.
    let id = transport
        .post("dm-u-rich", "⏳ Working on it")
        .await
        .unwrap();
    assert_eq!(id.as_deref(), Some("new-post"));
    transport
        .edit(
            "dm-u-rich",
            "new-post",
            "⏳ Working on it\n• reading skill yapcad",
        )
        .await
        .unwrap();
    transport.delete("dm-u-rich", "new-post").await.unwrap();
    {
        let state = state.lock().unwrap();
        let tail: Vec<(&str, &str)> = state
            .requests
            .iter()
            .rev()
            .take(3)
            .map(|request| (request.method.as_str(), request.path.as_str()))
            .collect();
        assert_eq!(
            tail,
            [
                ("DELETE", "/api/v4/posts/new-post"),
                ("PUT", "/api/v4/posts/new-post/patch"),
                ("POST", "/api/v4/posts"),
            ]
        );
        let patch = state
            .requests
            .iter()
            .find(|request| request.method == "PUT")
            .unwrap();
        assert_eq!(
            patch.body["message"],
            "⏳ Working on it\n• reading skill yapcad"
        );
    }

    // The WebSocket drops; a post arrives meanwhile. On reconnecting, the
    // transport fetches it, once, and not the posts it already had.
    state.lock().unwrap().posts.insert(
        "dm-u-rich".into(),
        vec![
            post("p3", "u-rich", "dm-u-rich", "hello", now + 1),
            post("p5", "u-rich", "dm-u-rich", "while you were away", now + 5),
        ],
    );
    server.push.send(Push::Close).unwrap();
    assert_eq!(
        next(&mut received).await,
        inbound("rich", "dm-u-rich", "while you were away")
    );
    until("the second WebSocket", || {
        state.lock().unwrap().connections == 2
    })
    .await;
    // The same post over the new WebSocket is not handled again.
    server
        .push
        .send(posted(
            "D",
            post("p5", "u-rich", "dm-u-rich", "while you were away", now + 5),
        ))
        .unwrap();
    server
        .push
        .send(posted(
            "D",
            post("p6", "u-pat", "dm-u-pat", "and me", now + 6),
        ))
        .unwrap();
    assert_eq!(
        next(&mut received).await,
        inbound("pat", "dm-u-pat", "and me")
    );
    {
        let state = state.lock().unwrap();
        let fetched: Vec<&str> = state
            .requests
            .iter()
            .filter(|request| request.path.contains("/posts?since="))
            .map(|request| request.path.as_str())
            .collect();
        // Since the newest post it had seen, the stranger's.
        assert!(
            fetched
                .contains(&format!("/api/v4/channels/dm-u-rich/posts?since={}", now + 2).as_str()),
            "{fetched:?}"
        );
    }
    // Files come with the post, and are fetched only when asked for.
    let mut with_files = post("p7", "u-rich", "dm-u-rich", "", now + 7);
    with_files["file_ids"] = json!(["f1"]);
    with_files["metadata"] = json!({"files": [
        {"id": "f1", "name": "chart.png", "mime_type": "image/png", "size": 15},
    ]});
    server.push.send(posted("D", with_files)).unwrap();
    let message = next(&mut received).await;
    assert_eq!(message.text, "");
    assert_eq!(
        message.attachments,
        [Attachment {
            id: "f1".into(),
            name: "chart.png".into(),
            mime: Some("image/png".into()),
            size: Some(15),
        }]
    );
    assert!(
        !state
            .lock()
            .unwrap()
            .requests
            .iter()
            .any(|request| request.path.starts_with("/api/v4/files/"))
    );
    let attachment = &message.attachments[0];
    assert_eq!(
        transport.fetch(attachment, 1000).await.unwrap(),
        b"contents of f1"
    );
    // A file larger than the limit is refused, not read whole: by its
    // length, or as it is read when the server gives no length.
    let error = transport.fetch(attachment, 4).await.unwrap_err();
    assert!(
        format!("{error:#}").contains("larger than 4 bytes"),
        "{error:#}"
    );
    let unsized_file = Attachment {
        id: "unsized1".into(),
        ..attachment.clone()
    };
    assert_eq!(
        transport.fetch(&unsized_file, 1000).await.unwrap(),
        b"contents of unsized1"
    );
    let error = transport.fetch(&unsized_file, 4).await.unwrap_err();
    assert!(
        format!("{error:#}").contains("larger than 4 bytes"),
        "{error:#}"
    );

    // The drop was logged as a failed receive, and nothing else failed.
    let error = failed.try_recv().unwrap();
    assert!(error.contains("closed the WebSocket"), "{error}");
    assert!(failed.try_recv().is_err());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_bad_token_or_an_untrusted_certificate_is_an_error() {
    let server = start_server().await;
    let url = format!("https://localhost:{}", server.port);

    let wrong = Mattermost::new(&url, "wrong", Some(&fixture("ca.pem")), vec![]).unwrap();
    let error = format!("{:#}", wrong.receive().await.unwrap_err());
    assert!(error.contains("refused the bot token"), "{error}");
    assert!(!error.contains("wrong"), "{error}");

    // Without the test authority, the server's certificate is not trusted.
    let untrusting = Mattermost::new(&url, TOKEN, None, vec![]).unwrap();
    let error = format!("{:#}", untrusting.receive().await.unwrap_err());
    assert!(error.to_lowercase().contains("certificate"), "{error}");
    assert_eq!(server.state.lock().unwrap().connections, 0);
}
