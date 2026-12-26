use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use mensor_hand::{Capabilities, Core, Effect};
use mensor_protocol::{Call, CallId, CallResult, FromHand, Hello, Refusal, Reply};
use tokio::sync::mpsc;
use tokio::task::{AbortHandle, JoinHandle};
use tokio::time::{Instant, sleep_until};

use crate::transport::{Dial, DialError, Incoming, Link};

/// How a hand runs.
#[derive(Clone)]
pub struct Config {
    /// How the hand reaches its mind.
    pub dial: Arc<dyn Dial>,
    /// What the hand can do.
    pub capabilities: Capabilities,
    /// How long to wait between dials.
    pub backoff: Backoff,
    /// How often to show a quiet connection is alive.
    pub ping: Duration,
    /// How long a hand keeps dialling a mind that is not made yet before it
    /// gives up: a clone whose fork never finished.
    pub give_up: Duration,
}

impl Config {
    /// A hand that reaches its mind through `dial`, with these capabilities.
    pub fn new(dial: impl Dial + 'static, capabilities: Capabilities) -> Self {
        Self::over(Arc::new(dial), capabilities)
    }

    /// The same, through a dial other hands share.
    pub fn over(dial: Arc<dyn Dial>, capabilities: Capabilities) -> Self {
        Self {
            dial,
            capabilities,
            backoff: Backoff::default(),
            ping: Duration::from_secs(20),
            give_up: Duration::from_mins(2),
        }
    }
}

/// The wait between dials: it doubles from `min` to `max`, and each wait is
/// cut by a random part so that hands started together do not dial together.
#[derive(Clone, Copy, Debug)]
pub struct Backoff {
    /// The first wait.
    pub min: Duration,
    /// The longest wait.
    pub max: Duration,
}

impl Default for Backoff {
    fn default() -> Self {
        Self {
            min: Duration::from_millis(100),
            max: Duration::from_secs(5),
        }
    }
}

impl Backoff {
    fn wait(self, attempt: u32) -> Duration {
        let doubled = self.min.saturating_mul(1 << attempt.min(16));
        let full = doubled.min(self.max);
        // The random part comes from the system each time, never from state a
        // copy of the process would share with it.
        let mut random = [0u8; 1];
        let cut = if getrandom::fill(&mut random).is_ok() {
            u32::from(random[0])
        } else {
            0
        };
        full.saturating_sub(full / 2 * cut / 255)
    }
}

/// How a hand ended, when it did not fail.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ended {
    /// It was told to stop.
    Stopped,
    /// Its mind let it go.
    Released,
}

/// Why a hand gave up.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// The host's address or the token cannot be used.
    #[error("the host's address or token cannot be used: {0}")]
    Config(String),
    /// The host turned the hand away, and dialling again would not help.
    #[error("the mind's host refused this hand: {}", .0.reason())]
    Refused(Refusal),
    /// The host did not accept the hand's token, and why.
    #[error("the mind's host did not accept this hand's token: {0}")]
    Unauthorized(String),
    /// The host has no token, so it serves only its own machine, and the
    /// hand dialled it by an address that is not one of the machine's own.
    #[error(
        "the mind's host has no token, so it serves only hands that dial it as localhost or a loopback address"
    )]
    NotLocal,
    /// The dial was answered 403 by something else: the host, or a proxy in
    /// front of it, with what it said.
    #[error("the dial was refused: {0}")]
    Forbidden(String),
}

/// A random boot for a hand process that starts from nothing.
///
/// # Panics
///
/// If the system has no randomness to give.
pub fn boot() -> String {
    use std::fmt::Write;

    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).expect("the system has randomness");
    bytes
        .iter()
        .fold(String::with_capacity(32), |mut hex, byte| {
            let _ = write!(hex, "{byte:02x}");
            hex
        })
}

enum Control {
    Redial,
    Stop,
}

/// A way to reach a running hand.
#[derive(Clone, Debug)]
pub struct Handle {
    control: mpsc::UnboundedSender<Control>,
}

impl Handle {
    /// Drops the connection and dials again at once.
    pub fn redial(&self) {
        let _ = self.control.send(Control::Redial);
    }

    /// Stops the hand. Calls it is running are dropped. A hand whose every
    /// handle is dropped runs on, until it is refused.
    pub fn stop(&self) {
        let _ = self.control.send(Control::Stop);
    }
}

/// Starts a hand on its own task.
pub fn start(core: Core, config: Config) -> (Handle, JoinHandle<Result<Ended, Error>>) {
    let (control, controls) = mpsc::unbounded_channel();
    let driver = Driver::new(core, config, controls);
    (Handle { control }, tokio::spawn(driver.run()))
}

struct Driver {
    core: Core,
    config: Config,
    controls: mpsc::UnboundedReceiver<Control>,
    /// Whether every handle has been dropped, so no control can come.
    unheld: bool,
    tasks: HashMap<CallId, AbortHandle>,
    done: mpsc::UnboundedSender<(CallId, Reply)>,
    finished: mpsc::UnboundedReceiver<(CallId, Reply)>,
}

/// How a connection, or a wait for one, ended.
enum Closed {
    /// Dial again after the backoff.
    Dropped,
    /// Dial again at once.
    Redial,
    /// The hand was told to stop.
    Stopped,
    /// The host refused the hand.
    Refused(Refusal),
}

impl Driver {
    fn new(mut core: Core, config: Config, controls: mpsc::UnboundedReceiver<Control>) -> Self {
        // This process runs none of the calls the core was stored or copied
        // with.
        core.interrupted();
        let (done, finished) = mpsc::unbounded_channel();
        Self {
            core,
            config,
            controls,
            unheld: false,
            tasks: HashMap::new(),
            done,
            finished,
        }
    }

    async fn run(mut self) -> Result<Ended, Error> {
        let (mind, hand) = (self.core.mind().clone(), self.core.hand().clone());
        let mut attempt = 0;
        // Since when the host has said the mind is not made yet.
        let mut refused_since = None;
        // Why the last dial failed, while none has succeeded since: told
        // once, not at every try.
        let mut failing: Option<String> = None;
        loop {
            let hello = self.core.hello(self.config.capabilities.declare());
            let dialled = match self.dial(hello).await {
                Ok(dialled) => dialled,
                Err(Closed::Stopped) => return Ok(Ended::Stopped),
                Err(_) => continue,
            };
            let ended = match dialled {
                Ok(link) => {
                    tracing::info!(%mind, %hand, "connected to the mind's host");
                    failing = None;
                    let since = Instant::now();
                    let ended = self.serve(link).await;
                    // One that ended at once, refused or as its mind failed,
                    // was never of use: the backoff goes on.
                    if since.elapsed() > self.config.backoff.max {
                        attempt = 0;
                    }
                    ended
                }
                Err(DialError::Fail(error)) => return Err(error),
                Err(DialError::Refused(refusal)) => Closed::Refused(refusal),
                Err(DialError::Retry(reason)) => {
                    if failing.as_ref() != Some(&reason) {
                        tracing::warn!(%mind, %hand, %reason, "the mind's host cannot be reached: trying again");
                        failing = Some(reason);
                    }
                    Closed::Dropped
                }
            };
            // Only refusals one after another count toward giving up: a
            // host that was away is no reason to.
            if !matches!(ended, Closed::Refused(_)) {
                refused_since = None;
            }
            let ended = match ended {
                Closed::Refused(Refusal::Released) => {
                    tracing::info!(
                        %mind,
                        %hand,
                        "the mind let this hand go, or has ended: no hand of this name joins it again"
                    );
                    return Ok(Ended::Released);
                }
                Closed::Refused(refusal) if !refusal.is_final() => {
                    let since = *refused_since.get_or_insert_with(Instant::now);
                    if since.elapsed() >= self.config.give_up {
                        return Err(Error::Refused(refusal));
                    }
                    tracing::debug!(%mind, %hand, reason = refusal.reason(), "refused for now");
                    let wait = self.config.backoff.wait(attempt);
                    attempt += 1;
                    self.wait(wait).await
                }
                Closed::Dropped => {
                    let wait = self.config.backoff.wait(attempt);
                    attempt += 1;
                    self.wait(wait).await
                }
                other => other,
            };
            match ended {
                Closed::Stopped => return Ok(Ended::Stopped),
                Closed::Refused(refusal) if refusal.is_final() => {
                    return Err(Error::Refused(refusal));
                }
                Closed::Dropped | Closed::Redial | Closed::Refused(_) => {}
            }
        }
    }

    /// Dials the mind's host, until the dial ends or a control cuts it
    /// short: told to stop, a hand stops at once, however long a dial takes.
    /// A call that ends meanwhile is taken once the dial has ended: `hello`
    /// says it still runs, so its result must follow.
    async fn dial(&mut self, hello: Hello) -> Result<Result<Box<dyn Link>, DialError>, Closed> {
        let dial = Arc::clone(&self.config.dial);
        let dialling = dial.dial(self.core.mind().clone(), hello);
        tokio::pin!(dialling);
        loop {
            tokio::select! {
                dialled = &mut dialling => return Ok(dialled),
                control = self.controls.recv(), if !self.unheld => {
                    if let Some(closed) = self.control(control.as_ref()) {
                        return Err(closed);
                    }
                }
            }
        }
    }

    /// Carries one connection until it ends.
    async fn serve(&mut self, mut link: Box<dyn Link>) -> Closed {
        // The first at once: a host may go by the last, and so needs one.
        let mut ping = tokio::time::interval(self.config.ping);
        loop {
            tokio::select! {
                incoming = link.receive() => match incoming {
                    Incoming::Message(message) => {
                        // Calls that ended first are told first, so that a
                        // cancel never overtakes a call that has ended.
                        while let Ok((id, reply)) = self.finished.try_recv() {
                            if let Some(result) = self.finish(id, reply)
                                && link.send(FromHand::Result(result)).await.is_err()
                            {
                                return Closed::Dropped;
                            }
                        }
                        for effect in self.core.receive(message) {
                            if let Some(send) = self.perform(effect)
                                && link.send(send).await.is_err()
                            {
                                return Closed::Dropped;
                            }
                        }
                    }
                    Incoming::Refused(refusal) => return Closed::Refused(refusal),
                    Incoming::Closed => return Closed::Dropped,
                },
                Some((id, reply)) = self.finished.recv() => {
                    if let Some(result) = self.finish(id, reply)
                        && link.send(FromHand::Result(result)).await.is_err()
                    {
                        return Closed::Dropped;
                    }
                }
                control = self.controls.recv(), if !self.unheld => {
                    if let Some(ended) = self.control(control.as_ref()) {
                        link.close().await;
                        return ended;
                    }
                }
                _ = ping.tick() => {
                    if link.ping().await.is_err() {
                        return Closed::Dropped;
                    }
                }
            }
        }
    }

    /// Waits out a backoff. Calls that finish meanwhile are held.
    async fn wait(&mut self, wait: Duration) -> Closed {
        let until = Instant::now() + wait;
        loop {
            tokio::select! {
                () = sleep_until(until) => return Closed::Dropped,
                Some((id, reply)) = self.finished.recv() => {
                    self.finish(id, reply);
                }
                control = self.controls.recv(), if !self.unheld => {
                    if let Some(ended) = self.control(control.as_ref()) {
                        return ended;
                    }
                }
            }
        }
    }

    /// Does what the core asks, and returns what must be sent to the mind.
    fn perform(&mut self, effect: Effect) -> Option<FromHand> {
        match effect {
            Effect::Start(call) => self.start(call).map(FromHand::Result),
            Effect::Cancel(id) => {
                if let Some(task) = self.tasks.remove(&id) {
                    task.abort();
                }
                self.core
                    .finished(id, Reply::Error("cancelled".into()))
                    .map(FromHand::Result)
            }
            Effect::Send(message) => Some(message),
        }
    }

    /// Starts a call on its own task. A call the hand cannot start finishes
    /// at once, with the error to send.
    fn start(&mut self, call: Call) -> Option<CallResult> {
        let Call {
            id,
            capability,
            operation,
            input,
        } = call;
        let Some(provider) = self.config.capabilities.get(&capability) else {
            let error = format!("this hand has no capability named {capability}");
            return self.core.finished(id, Reply::Error(error));
        };
        let done = self.done.clone();
        let task = tokio::spawn(async move {
            let reply = provider.call(&operation, input).await;
            let _ = done.send((id, reply));
        });
        self.tasks.insert(id, task.abort_handle());
        None
    }

    fn finish(&mut self, id: CallId, reply: Reply) -> Option<CallResult> {
        self.tasks.remove(&id);
        self.core.finished(id, reply)
    }

    /// Handles one control message. `Some` ends the connection or the wait.
    fn control(&mut self, control: Option<&Control>) -> Option<Closed> {
        match control {
            Some(Control::Redial) => Some(Closed::Redial),
            None => {
                self.unheld = true;
                None
            }
            Some(Control::Stop) => {
                for (_, task) in self.tasks.drain() {
                    task.abort();
                }
                Some(Closed::Stopped)
            }
        }
    }
}

impl Drop for Driver {
    /// A hand that ends, released or refused, stops the calls it runs: the
    /// process it shares with other hands goes on.
    fn drop(&mut self) {
        for (_, task) in self.tasks.drain() {
            task.abort();
        }
    }
}

#[cfg(test)]
mod tests {
    use mensor_hand::{Core, Limits};
    use mensor_protocol::{FromMind, Name};

    use super::*;
    use crate::BoxFuture;

    /// A host that never answers a dial.
    struct Silent;

    impl Dial for Silent {
        fn dial(&self, _: Name, _: Hello) -> BoxFuture<'_, Result<Box<dyn Link>, DialError>> {
            Box::pin(std::future::pending())
        }
    }

    /// A mind's end of a hand's connections. Each dial is told in `dials`, and
    /// answered once `answers` lets it.
    struct Mind {
        answers: tokio::sync::Semaphore,
        dials: mpsc::UnboundedSender<(Hello, mpsc::UnboundedSender<Incoming>)>,
        sent: mpsc::UnboundedSender<FromHand>,
    }

    struct Wire {
        sent: mpsc::UnboundedSender<FromHand>,
        incoming: mpsc::UnboundedReceiver<Incoming>,
    }

    impl Dial for Arc<Mind> {
        fn dial(&self, _: Name, hello: Hello) -> BoxFuture<'_, Result<Box<dyn Link>, DialError>> {
            Box::pin(async move {
                let (link, incoming) = mpsc::unbounded_channel();
                self.dials.send((hello, link)).unwrap();
                self.answers.acquire().await.unwrap().forget();
                let sent = self.sent.clone();
                Ok(Box::new(Wire { sent, incoming }) as Box<dyn Link>)
            })
        }
    }

    impl Link for Wire {
        fn send(&mut self, message: FromHand) -> BoxFuture<'_, Result<(), crate::Gone>> {
            let _ = self.sent.send(message);
            Box::pin(async { Ok(()) })
        }

        fn receive(&mut self) -> BoxFuture<'_, Incoming> {
            Box::pin(async { self.incoming.recv().await.unwrap_or(Incoming::Closed) })
        }
    }

    /// A capability whose one operation returns once it is let.
    struct Gate(Arc<tokio::sync::Notify>);

    impl mensor_hand::Capability for Gate {
        fn declare(&self) -> mensor_protocol::CapabilityDecl {
            mensor_protocol::CapabilityDecl {
                name: "gate".into(),
                operations: Vec::new(),
            }
        }

        fn call(&self, _: &str, _: serde_json::Value) -> mensor_hand::CallFuture<'_> {
            Box::pin(async {
                self.0.notified().await;
                Reply::Output(serde_json::json!("done"))
            })
        }
    }

    #[tokio::test]
    async fn a_call_that_ends_while_the_hand_dials_is_told_once_it_has() {
        let (dials, mut dialled) = mpsc::unbounded_channel();
        let (sent, mut told) = mpsc::unbounded_channel();
        let mind = Arc::new(Mind {
            answers: tokio::sync::Semaphore::new(1),
            dials,
            sent,
        });
        let gate = Arc::new(tokio::sync::Notify::new());
        let core = Core::new(
            Name::new("m").unwrap(),
            Name::new("a1").unwrap(),
            boot(),
            Limits::default(),
        );
        let capabilities = Capabilities::new().with(Gate(Arc::clone(&gate)));
        let (_handle, _task) = start(core, Config::new(Arc::clone(&mind), capabilities));

        let (_, link) = dialled.recv().await.unwrap();
        let call = mensor_protocol::Call {
            id: 1,
            capability: "gate".into(),
            operation: "wait".into(),
            input: serde_json::Value::Null,
        };
        assert!(link.send(Incoming::Message(FromMind::Call(call))).is_ok());
        drop(link);
        // The hand dials again, with the call running, and it ends then.
        let (hello, _link) = dialled.recv().await.unwrap();
        assert_eq!(hello.running, [1]);
        gate.notify_one();
        for _ in 0..10 {
            tokio::task::yield_now().await;
        }
        mind.answers.add_permits(1);
        let result = tokio::time::timeout(Duration::from_secs(5), told.recv()).await;
        assert!(
            matches!(&result, Ok(Some(FromHand::Result(result))) if result.id == 1),
            "{result:?}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_hand_whose_connections_end_at_once_dials_less_and_less() {
        let (dials, mut dialled) = mpsc::unbounded_channel();
        let (sent, _heard) = mpsc::unbounded_channel();
        let mind = Arc::new(Mind {
            answers: tokio::sync::Semaphore::new(1000),
            dials,
            sent,
        });
        let name = |name| Name::new(name).unwrap();
        let core = Core::new(name("m"), name("a1"), "boot", Limits::default());
        let (_hand, task) = start(core, Config::new(mind, Capabilities::new()));
        // Its mind takes each connection, and drops it.
        let mut count = 0;
        let counting = async {
            while dialled.recv().await.is_some() {
                count += 1;
            }
        };
        let minute = tokio::time::timeout(Duration::from_mins(1), counting);
        assert!(minute.await.is_err());
        assert!((10..40).contains(&count), "{count} dials in a minute");
        task.abort();
    }

    #[tokio::test]
    async fn a_hand_told_to_stop_stops_while_it_dials() {
        let core = Core::new(
            Name::new("m").unwrap(),
            Name::new("a1").unwrap(),
            boot(),
            Limits::default(),
        );
        let (handle, ended) = start(core, Config::new(Silent, Capabilities::new()));
        tokio::task::yield_now().await;
        handle.stop();
        let ended = tokio::time::timeout(Duration::from_secs(5), ended).await;
        assert!(matches!(ended, Ok(Ok(Ok(Ended::Stopped)))), "{ended:?}");
    }
}
