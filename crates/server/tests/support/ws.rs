//! WebSocket clients for tests that play over the game socket.

use std::net::SocketAddr;
use std::time::Duration;

use axum::Router;
use futures_util::{SinkExt, StreamExt};
use serde_json::Value;
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::{self, Message};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

pub type Client = WebSocketStream<MaybeTlsStream<TcpStream>>;

/// Serves `app` on a free local port.
pub async fn serve(app: Router) -> SocketAddr {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    addr
}

pub fn request(
    addr: SocketAddr,
    room: &str,
    cookie: Option<&str>,
    origin: &str,
) -> tungstenite::handshake::client::Request {
    let mut request = format!("ws://{addr}/api/rooms/{room}/ws")
        .into_client_request()
        .unwrap();
    if let Some(cookie) = cookie {
        request
            .headers_mut()
            .insert("cookie", cookie.parse().unwrap());
    }
    request
        .headers_mut()
        .insert("origin", origin.parse().unwrap());
    request
}

pub async fn open(
    addr: SocketAddr,
    room: &str,
    cookie: Option<&str>,
    origin: &str,
) -> Result<Client, tungstenite::Error> {
    tokio_tungstenite::connect_async(request(addr, room, cookie, origin))
        .await
        .map(|(client, _)| client)
}

/// The HTTP status a refused upgrade answered with.
pub async fn refused(addr: SocketAddr, room: &str, cookie: Option<&str>, origin: &str) -> u16 {
    match open(addr, room, cookie, origin).await {
        Err(tungstenite::Error::Http(response)) => response.status().as_u16(),
        other => panic!("expected a refusal, got {:?}", other.map(|_| ())),
    }
}

/// The next JSON message matching `wanted`, skipping control frames and
/// other messages; fails if none arrives within 2 s overall.
pub async fn recv_where(client: &mut Client, wanted: impl Fn(&Value) -> bool) -> Value {
    recv_within(client, Duration::from_secs(2), wanted).await
}

/// Like `recv_where`, with the overall deadline given.
pub async fn recv_within(
    client: &mut Client,
    within: Duration,
    wanted: impl Fn(&Value) -> bool,
) -> Value {
    let deadline = tokio::time::Instant::now() + within;
    loop {
        let frame = tokio::time::timeout_at(deadline, client.next())
            .await
            .expect("the message in time")
            .expect("the socket is open")
            .unwrap();
        if let Message::Text(text) = frame {
            let message = serde_json::from_str(&text).unwrap();
            if wanted(&message) {
                return message;
            }
        }
    }
}

/// The next JSON message.
pub async fn recv(client: &mut Client) -> Value {
    recv_where(client, |_| true).await
}

/// The next message of type `kind`.
pub async fn recv_type(client: &mut Client, kind: &str) -> Value {
    recv_where(client, |m| m["type"] == kind).await
}

pub async fn send(client: &mut Client, message: Value) {
    client
        .send(Message::Text(message.to_string().into()))
        .await
        .unwrap();
}

/// Like `recv_where`, without its 2 s deadline (the caller sets one).
pub async fn recv_where_patiently(client: &mut Client, wanted: impl Fn(&Value) -> bool) -> Value {
    loop {
        match client.next().await {
            Some(Ok(Message::Text(text))) => {
                let message: Value = serde_json::from_str(&text).unwrap();
                if wanted(&message) {
                    return message;
                }
            }
            Some(Ok(_)) => {}
            other => panic!("the socket ended: {other:?}"),
        }
    }
}
