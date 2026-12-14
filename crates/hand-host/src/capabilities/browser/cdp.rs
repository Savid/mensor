//! A small client of CDP, the protocol Chrome's developer tools speak.
//!
//! Each request is a struct that names its method and the shape of its
//! answer ([`Method`]). The client numbers the requests, matches each answer
//! to its request, and hands every event to whoever listens. It speaks over
//! either of the two ways a browser offers CDP: the pipe a browser it starts
//! reads on fd 3 and writes on fd 4, each message ending in a NUL byte, or a
//! WebSocket to a browser already running.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::{broadcast, mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio_tungstenite::tungstenite::Message;

/// How long a request waits for its answer.
const ANSWER: Duration = Duration::from_mins(1);

/// The largest message read from a pipe. A full-page screenshot is the
/// largest a browser sends.
const MAX_MESSAGE: usize = 64 * 1024 * 1024;

/// One CDP request: its parameters, its method's name, and what it answers.
pub(crate) trait Method: Serialize {
    /// Such as `Page.navigate`.
    const NAME: &'static str;
    /// The answer's `result`.
    type Response: DeserializeOwned;
}

/// Something the browser said of its own accord.
#[derive(Clone, Debug)]
pub(crate) struct Event {
    pub(crate) method: String,
    /// The session it came from, or `None` for the browser's own.
    pub(crate) session: Option<String>,
    pub(crate) params: Value,
}

type Waiting = HashMap<u64, oneshot::Sender<Result<Value, String>>>;

/// A connection to one browser. Clones share it.
#[derive(Clone)]
pub(crate) struct Client {
    out: mpsc::UnboundedSender<String>,
    waiting: Arc<Mutex<Waiting>>,
    next: Arc<AtomicU64>,
    events: broadcast::Sender<Event>,
    /// Every event, none dropped, for the one task that must see them all.
    all: mpsc::UnboundedSender<Event>,
    gone: Arc<Mutex<Option<String>>>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Envelope<'a, P> {
    id: u64,
    method: &'static str,
    params: &'a P,
    #[serde(skip_serializing_if = "Option::is_none")]
    session_id: Option<&'a str>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Incoming {
    id: Option<u64>,
    result: Option<Value>,
    error: Option<Failure>,
    method: Option<String>,
    params: Option<Value>,
    session_id: Option<String>,
}

#[derive(Deserialize)]
struct Failure {
    message: String,
    #[serde(default)]
    data: Option<String>,
}

impl Client {
    /// A client that writes its requests to the returned receiver, and the
    /// receiver of every event, in order.
    pub(crate) fn new() -> (
        Self,
        mpsc::UnboundedReceiver<String>,
        mpsc::UnboundedReceiver<Event>,
    ) {
        let (out, requests) = mpsc::unbounded_channel();
        let (all, events) = mpsc::unbounded_channel();
        let client = Self {
            out,
            waiting: Arc::default(),
            next: Arc::new(AtomicU64::new(1)),
            events: broadcast::channel(1024).0,
            all,
            gone: Arc::default(),
        };
        (client, requests, events)
    }

    /// Sends a request, to a session or to the browser, and waits for its
    /// answer.
    pub(crate) async fn send<M: Method>(
        &self,
        session: Option<&str>,
        params: &M,
    ) -> Result<M::Response, String> {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let text = serde_json::to_string(&Envelope {
            id,
            method: M::NAME,
            params,
            session_id: session,
        })
        .map_err(|error| format!("{} could not be written: {error}", M::NAME))?;
        let (tell, answer) = oneshot::channel();
        lock(&self.waiting).insert(id, tell);
        if let Some(why) = self.gone() {
            lock(&self.waiting).remove(&id);
            return Err(why);
        }
        if self.out.send(text).is_err() {
            lock(&self.waiting).remove(&id);
            return Err("the browser is gone".into());
        }
        let value = match tokio::time::timeout(ANSWER, answer).await {
            Ok(Ok(answer)) => answer.map_err(|error| format!("{}: {error}", M::NAME))?,
            Ok(Err(_)) => return Err(self.gone().unwrap_or_else(|| "the browser is gone".into())),
            Err(_) => {
                lock(&self.waiting).remove(&id);
                return Err(format!("the browser did not answer {} in time", M::NAME));
            }
        };
        serde_json::from_value(value)
            .map_err(|error| format!("the answer to {} was not understood: {error}", M::NAME))
    }

    /// Every event from now on. A listener that falls behind misses some.
    pub(crate) fn subscribe(&self) -> broadcast::Receiver<Event> {
        self.events.subscribe()
    }

    /// Why the browser can no longer be reached, if it cannot.
    pub(crate) fn gone(&self) -> Option<String> {
        lock(&self.gone).clone()
    }

    /// Takes one message from the browser.
    pub(crate) fn receive(&self, text: &str) {
        let Ok(incoming) = serde_json::from_str::<Incoming>(text) else {
            tracing::debug!("the browser sent a message that is not CDP");
            return;
        };
        if let Some(id) = incoming.id {
            let Some(tell) = lock(&self.waiting).remove(&id) else {
                return;
            };
            let answer = match incoming.error {
                Some(failure) => Err(match failure.data {
                    Some(data) => format!("{} ({data})", failure.message),
                    None => failure.message,
                }),
                None => Ok(incoming.result.unwrap_or(Value::Null)),
            };
            let _ = tell.send(answer);
        } else if let Some(method) = incoming.method {
            let event = Event {
                method,
                session: incoming.session_id,
                params: incoming.params.unwrap_or(Value::Null),
            };
            let _ = self.all.send(event.clone());
            let _ = self.events.send(event);
        }
    }

    /// Fails every request still waiting, and every later one, with `why`.
    pub(crate) fn close(&self, why: &str) {
        let mut gone = lock(&self.gone);
        if gone.is_none() {
            *gone = Some(why.to_owned());
        }
        drop(gone);
        for (_, tell) in lock(&self.waiting).drain() {
            let _ = tell.send(Err(why.to_owned()));
        }
    }
}

/// Carries CDP over a pipe: `requests` written to `to`, each ending in a NUL
/// byte, and every NUL-ended message read from `from` given to `client`.
pub(crate) fn over_pipe(
    client: &Client,
    mut requests: mpsc::UnboundedReceiver<String>,
    mut to: impl AsyncWrite + Unpin + Send + 'static,
    mut from: impl AsyncRead + Unpin + Send + 'static,
) -> [JoinHandle<()>; 2] {
    let writer = tokio::spawn(async move {
        while let Some(text) = requests.recv().await {
            let mut bytes = text.into_bytes();
            bytes.push(0);
            if to.write_all(&bytes).await.is_err() {
                break;
            }
        }
    });
    let reading = client.clone();
    let reader = tokio::spawn(async move {
        let mut buffer = Vec::new();
        let mut chunk = vec![0u8; 64 * 1024];
        loop {
            let read = match from.read(&mut chunk).await {
                Ok(0) | Err(_) => break,
                Ok(read) => read,
            };
            // Only the bytes just read can end a message: each byte is
            // looked at once, and the messages ended are taken out at once.
            let mut start = 0;
            let mut scan = buffer.len();
            buffer.extend_from_slice(&chunk[..read]);
            while let Some(at) = buffer[scan..].iter().position(|&byte| byte == 0) {
                let end = scan + at;
                reading.receive(&String::from_utf8_lossy(&buffer[start..end]));
                start = end + 1;
                scan = start;
            }
            buffer.drain(..start);
            if buffer.len() > MAX_MESSAGE {
                reading.close("the browser sent a message too large to read");
                return;
            }
        }
        reading.close("the browser closed its pipe");
    });
    [writer, reader]
}

/// Carries CDP over a WebSocket to `url`, a browser's
/// `webSocketDebuggerUrl`.
pub(crate) async fn over_websocket(
    client: &Client,
    mut requests: mpsc::UnboundedReceiver<String>,
    url: &str,
) -> Result<[JoinHandle<()>; 2], String> {
    let (socket, _) = tokio_tungstenite::connect_async(url)
        .await
        .map_err(|error| format!("the browser at {url} could not be reached: {error}"))?;
    let (mut sink, mut stream) = socket.split();
    let writer = tokio::spawn(async move {
        while let Some(text) = requests.recv().await {
            if sink.send(Message::text(text)).await.is_err() {
                break;
            }
        }
    });
    let reading = client.clone();
    let reader = tokio::spawn(async move {
        while let Some(Ok(message)) = stream.next().await {
            match message {
                Message::Text(text) => reading.receive(text.as_str()),
                Message::Close(_) => break,
                _ => {}
            }
        }
        reading.close("the browser closed its WebSocket");
    });
    Ok([writer, reader])
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capabilities::browser::methods::{Empty, Navigate};

    #[tokio::test]
    async fn answers_find_their_requests_and_events_reach_every_listener() {
        let (client, mut requests, mut all) = Client::new();
        let mut events = client.subscribe();
        let asking = client.clone();
        let asked = tokio::spawn(async move {
            asking
                .send(
                    Some("S1"),
                    &Navigate {
                        url: "https://example.org/",
                    },
                )
                .await
        });
        let request: Value = serde_json::from_str(&requests.recv().await.unwrap()).unwrap();
        assert_eq!(request["method"], "Page.navigate");
        assert_eq!(request["sessionId"], "S1");
        assert_eq!(request["params"]["url"], "https://example.org/");
        let id = request["id"].as_u64().unwrap();
        client.receive(
            r#"{"method":"Page.loadEventFired","sessionId":"S1","params":{"timestamp":1}}"#,
        );
        client.receive(&format!(
            r#"{{"id":{id},"result":{{"frameId":"F","loaderId":"L"}}}}"#
        ));
        let answer = asked.await.unwrap().unwrap();
        assert_eq!(answer.frame_id, "F");
        assert_eq!(all.recv().await.unwrap().method, "Page.loadEventFired");
        assert_eq!(events.recv().await.unwrap().session.as_deref(), Some("S1"));
    }

    #[tokio::test]
    async fn an_error_answer_and_a_closed_browser_fail_their_requests() {
        let (client, mut requests, _all) = Client::new();
        let asking = client.clone();
        let asked = tokio::spawn(async move {
            asking
                .send(None, &crate::capabilities::browser::methods::Enable {})
                .await
        });
        let request: Value = serde_json::from_str(&requests.recv().await.unwrap()).unwrap();
        let id = request["id"].as_u64().unwrap();
        client.receive(&format!(
            r#"{{"id":{id},"error":{{"code":-32000,"message":"No"}}}}"#
        ));
        assert_eq!(asked.await.unwrap().unwrap_err(), "Page.enable: No");

        let asking = client.clone();
        let asked = tokio::spawn(async move {
            asking
                .send(None, &crate::capabilities::browser::methods::Enable {})
                .await
        });
        requests.recv().await.unwrap();
        client.close("the browser exited");
        assert_eq!(
            asked.await.unwrap().unwrap_err(),
            "Page.enable: the browser exited"
        );
        let after: Result<Empty, String> = client
            .send(None, &crate::capabilities::browser::methods::Enable {})
            .await;
        assert_eq!(after.unwrap_err(), "the browser exited");
    }

    #[tokio::test]
    async fn a_pipe_splits_messages_on_nul_bytes() {
        let (client, requests, mut all) = Client::new();
        let (ours, theirs) = tokio::io::duplex(1024);
        let (from, to) = tokio::io::split(ours);
        let _tasks = over_pipe(&client, requests, to, from);
        let (mut their_read, mut their_write) = tokio::io::split(theirs);
        their_write
            .write_all(b"{\"method\":\"A.b\",\"params\":{}}\0{\"method\":\"C.d\"")
            .await
            .unwrap();
        their_write.write_all(b",\"params\":{}}\0").await.unwrap();
        assert_eq!(all.recv().await.unwrap().method, "A.b");
        assert_eq!(all.recv().await.unwrap().method, "C.d");
        let asking = client.clone();
        tokio::spawn(async move {
            let _ = asking
                .send(None, &crate::capabilities::browser::methods::Enable {})
                .await;
        });
        let mut got = vec![0u8; 256];
        let read = their_read.read(&mut got).await.unwrap();
        assert_eq!(got[read - 1], 0);
        assert!(String::from_utf8_lossy(&got[..read - 1]).contains("\"Page.enable\""));
    }

    #[tokio::test]
    async fn a_large_message_and_many_small_ones_are_read_in_linear_time() {
        let (client, requests, mut all) = Client::new();
        let (ours, theirs) = tokio::io::duplex(64 * 1024);
        let (from, to) = tokio::io::split(ours);
        let _tasks = over_pipe(&client, requests, to, from);
        let (_their_read, mut their_write) = tokio::io::split(theirs);
        let started = std::time::Instant::now();
        let big = format!(
            "{{\"method\":\"Big.one\",\"params\":{{\"data\":\"{}\"}}}}\0",
            "x".repeat(24 * 1024 * 1024)
        );
        let small = "{\"method\":\"Small.one\",\"params\":{}}\0".repeat(2000);
        tokio::spawn(async move {
            their_write.write_all(big.as_bytes()).await.unwrap();
            their_write.write_all(small.as_bytes()).await.unwrap();
        });
        assert_eq!(all.recv().await.unwrap().method, "Big.one");
        for _ in 0..2000 {
            assert_eq!(all.recv().await.unwrap().method, "Small.one");
        }
        // Scanning the whole buffer on each read took minutes for this.
        assert!(started.elapsed() < std::time::Duration::from_secs(20));
    }
}
