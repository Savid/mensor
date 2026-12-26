use std::future::Future;
use std::pin::Pin;
use std::sync::Once;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use mensor_protocol::{
    DETAIL, FromHand, FromMind, Hello, MAX_FRAME_BYTES, NOT_LOCAL, Name, PING, PONG, Refusal,
};
use tokio::net::TcpStream;
use tokio::time::{Instant, timeout};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::{HeaderValue, Response, StatusCode};
use tokio_tungstenite::tungstenite::protocol::{Message, WebSocketConfig};
use tokio_tungstenite::tungstenite::{self};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async_with_config};

use crate::Error;

/// A future a transport returns.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// A way for a hand to reach its mind.
///
/// The protocol names no transport, so a hand is given one. [`WebSocket`]
/// dials a host over the network. A host in the same process hands the hand
/// a transport that passes messages in memory.
pub trait Dial: Send + Sync {
    /// Opens a connection to the mind `mind` and says `hello` on it.
    fn dial(&self, mind: Name, hello: Hello) -> BoxFuture<'_, Result<Box<dyn Link>, DialError>>;
}

/// One connection to a mind. Dropping it ends the connection.
pub trait Link: Send {
    /// Sends one message.
    fn send(&mut self, message: FromHand) -> BoxFuture<'_, Result<(), Gone>>;

    /// Waits for what the mind sends next. A caller may drop this future and
    /// call again without losing a message.
    fn receive(&mut self) -> BoxFuture<'_, Incoming>;

    /// Shows a quiet connection is still alive, where the transport needs it.
    fn ping(&mut self) -> BoxFuture<'_, Result<(), Gone>> {
        Box::pin(async { Ok(()) })
    }

    /// Ends the connection in the transport's own polite way.
    fn close(self: Box<Self>) -> BoxFuture<'static, ()> {
        Box::pin(async {})
    }
}

/// What arrives on a connection.
#[derive(Debug)]
pub enum Incoming {
    /// A message from the mind.
    Message(FromMind),
    /// The host ended the connection, for this reason.
    Refused(Refusal),
    /// The connection is gone.
    Closed,
}

/// The connection is gone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Gone;

/// Why a dial did not connect.
#[derive(Debug, thiserror::Error)]
pub enum DialError {
    /// Dialling again may work.
    #[error("{0}")]
    Retry(String),
    /// The host turned the hand away.
    #[error("the host refused: {}", .0.reason())]
    Refused(Refusal),
    /// Dialling again cannot work.
    #[error(transparent)]
    Fail(Error),
}

/// Dials a mind's host over a WebSocket.
#[derive(Clone)]
pub struct WebSocket {
    url: String,
    token: Option<String>,
    /// How long a dial may take.
    pub connect_timeout: Duration,
}

impl WebSocket {
    /// A dialler for the host at `url`, such as `ws://127.0.0.1:7878`. A
    /// `wss://` address is dialled over TLS, trusting the system's roots.
    pub fn new(url: impl Into<String>) -> Self {
        Self {
            url: url.into(),
            token: None,
            connect_timeout: Duration::from_secs(10),
        }
    }

    /// Sends this bearer token with every dial, for a host that requires one.
    #[must_use]
    pub fn token(mut self, token: Option<String>) -> Self {
        self.token = token;
        self
    }
}

impl std::fmt::Debug for WebSocket {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WebSocket")
            .field("url", &self.url)
            .field("token", &self.token.as_ref().map(|_| ".."))
            .finish_non_exhaustive()
    }
}

/// The start of why a dial was refused, on one line: what the host's
/// [`DETAIL`] says, or else the body. A host's problem holds its `detail` word
/// for word, since none needs escaping in JSON; a proxy's says what it says,
/// but for the hand's own `token`, which it may have been sent back.
fn said(refused: &Response<Option<Vec<u8>>>, token: Option<&str>) -> String {
    let detail = refused.headers().get(DETAIL).map(HeaderValue::as_bytes);
    let said = detail.or(refused.body().as_deref());
    let mut text = String::from_utf8_lossy(said.unwrap_or_default()).into_owned();
    if let Some(token) = token {
        text = text.replace(token, "..");
    }
    let words: Vec<&str> = text.split_whitespace().collect();
    if words.is_empty() {
        return "no reason given".into();
    }
    words.join(" ").chars().take(200).collect()
}

/// Picks the cryptography a `wss://` dial uses. The first call in a process
/// decides, so a host that has already chosen keeps its choice.
fn tls() {
    static CHOSEN: Once = Once::new();
    CHOSEN.call_once(|| {
        let _ = rustls::crypto::ring::default_provider().install_default();
    });
}

impl Dial for WebSocket {
    fn dial(&self, mind: Name, hello: Hello) -> BoxFuture<'_, Result<Box<dyn Link>, DialError>> {
        Box::pin(async move {
            tls();
            let unusable =
                |error: &dyn std::fmt::Display| DialError::Fail(Error::Config(error.to_string()));
            // Its API's address, `http://` or `https://`, names the host as well.
            let url = self.url.trim_end_matches('/');
            let http = url.strip_prefix("http").map(|rest| format!("ws{rest}"));
            let url = http.as_deref().unwrap_or(url);
            let path = format!("/v1/minds/{mind}/attach");
            let mut request = format!("{url}{path}")
                .into_client_request()
                .map_err(|error| unusable(&error))?;
            if let Some(token) = &self.token {
                let bearer = HeaderValue::from_str(&format!("Bearer {token}"))
                    .map_err(|error| unusable(&error))?;
                request.headers_mut().insert("authorization", bearer);
            }
            let limits = WebSocketConfig::default()
                .max_message_size(Some(MAX_FRAME_BYTES))
                .max_frame_size(Some(MAX_FRAME_BYTES));
            let connecting = connect_async_with_config(request, Some(limits), false);
            let socket = match timeout(self.connect_timeout, connecting).await {
                Ok(Ok((socket, _))) => socket,
                Ok(Err(tungstenite::Error::Http(response)))
                    if response.status() == StatusCode::UNAUTHORIZED =>
                {
                    let said = said(&response, self.token.as_deref());
                    return Err(DialError::Fail(Error::Unauthorized(said)));
                }
                Ok(Err(tungstenite::Error::Http(response)))
                    if response.status() == StatusCode::FORBIDDEN =>
                {
                    let said = said(&response, self.token.as_deref());
                    return Err(DialError::Fail(if said.contains(NOT_LOCAL) {
                        Error::NotLocal
                    } else {
                        Error::Forbidden(said)
                    }));
                }
                Ok(Err(tungstenite::Error::Url(error))) => return Err(unusable(&error)),
                Ok(Err(tungstenite::Error::Http(response))) => {
                    let (status, said) =
                        (response.status(), said(&response, self.token.as_deref()));
                    let reason = format!("{status} from {url}{path}: {said}");
                    return Err(DialError::Retry(reason));
                }
                Ok(Err(error)) => return Err(DialError::Retry(error.to_string())),
                Err(_) => return Err(DialError::Retry("the dial timed out".into())),
            };
            let hello = FromHand::Hello(Box::new(hello)).encode();
            let mut socket = Socket {
                socket,
                heard: Instant::now(),
            };
            // It may hold megabytes of results, which a dead host takes none of.
            let sent = socket.put(Message::text(hello)).await;
            sent.map_err(|Gone| DialError::Retry("the host did not take the hello".into()))?;
            Ok(Box::new(socket) as Box<dyn Link>)
        })
    }
}

/// How long a connection may bring nothing, or take nothing it is sent,
/// before it is given up. The host answers each ping, so one that lives is
/// heard from well within it.
const SILENT: Duration = Duration::from_mins(1);

struct Socket {
    socket: WebSocketStream<MaybeTlsStream<TcpStream>>,
    /// When anything last came.
    heard: Instant,
}

impl Socket {
    async fn put(&mut self, message: Message) -> Result<(), Gone> {
        match timeout(SILENT, self.socket.send(message)).await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(_)) | Err(_) => Err(Gone),
        }
    }
}

impl Link for Socket {
    fn send(&mut self, message: FromHand) -> BoxFuture<'_, Result<(), Gone>> {
        Box::pin(self.put(Message::text(message.encode())))
    }

    fn receive(&mut self) -> BoxFuture<'_, Incoming> {
        Box::pin(async move {
            loop {
                let frame = self.socket.next().await;
                self.heard = Instant::now();
                match frame {
                    Some(Ok(Message::Text(text))) if text.as_str() == PONG => {}
                    Some(Ok(Message::Text(text))) => {
                        return match FromMind::decode(text.as_str()) {
                            Ok(message) => Incoming::Message(message),
                            Err(error) => {
                                tracing::warn!(%error, "the mind sent what the protocol does not define");
                                Incoming::Closed
                            }
                        };
                    }
                    Some(Ok(Message::Close(frame))) => {
                        if let Some(frame) = &frame {
                            let code = u16::from(frame.code);
                            tracing::info!(code, reason = %frame.reason, "the mind's host closed the connection");
                        }
                        let refusal = frame.and_then(|frame| Refusal::from_code(frame.code.into()));
                        return refusal.map_or(Incoming::Closed, Incoming::Refused);
                    }
                    Some(Ok(_)) => {}
                    Some(Err(_)) | None => return Incoming::Closed,
                }
            }
        })
    }

    fn ping(&mut self) -> BoxFuture<'_, Result<(), Gone>> {
        Box::pin(async move {
            if self.heard.elapsed() > SILENT {
                return Err(Gone);
            }
            self.put(Message::text(PING)).await
        })
    }

    fn close(mut self: Box<Self>) -> BoxFuture<'static, ()> {
        Box::pin(async move {
            let _ = timeout(SILENT, self.socket.close(None)).await;
        })
    }
}

// tungstenite logs each handshake through `log`, `Authorization` included:
// a build in which that could reach a logger does not compile.
const _: () = assert!(matches!(log::STATIC_MAX_LEVEL, log::LevelFilter::Off));
