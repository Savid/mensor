use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::time::Duration;

use mensor_api::Writing;
use mensor_mind::{
    Conflict, Fork, Item, Mind, MindRecord, MindSettings, ModelReply, ModelRequest, NoHand, Origin,
    Output, Report, Settings, Store, StoreError, Switch, Untold,
};
use mensor_protocol::{FromHand, FromMind, Hello, Name, Refusal};
use tokio::sync::{broadcast, mpsc, oneshot, watch};
use tokio::task::AbortHandle;
use tokio::time::timeout;

use crate::host::{Host, HostError, Inner, Slot};
use crate::model::{Model, ModelError};

/// How much those following a mind may fall behind before they miss some
/// of what it tells. One that does reads the history again, and has lost
/// only text the next stored step holds.
const TOLD: usize = 256;

/// What a mind's task is asked to do.
pub(crate) enum Command {
    Prompt {
        key: Option<String>,
        text: String,
        /// The mind that says it, when its parent or a child does.
        from: Option<Name>,
        reply: oneshot::Sender<Result<bool, Conflict>>,
    },
    Attach {
        hello: Box<Hello>,
        link: Link,
    },
    FromHand {
        hand: Name,
        link: u64,
        message: FromHand,
    },
    Detached {
        hand: Name,
        link: u64,
    },
    Model {
        seen: u64,
        result: Result<ModelReply, ModelError>,
    },
    /// A message the mind said reached the mind it was for, or could not.
    Told {
        key: String,
        result: Result<(), Untold>,
    },
    /// A mind the wait under `key` watches is at rest.
    Rested {
        key: String,
        mind: Name,
        report: Report,
    },
    /// The wait under `key` has run out of time, and this is what each mind
    /// it waits for is doing.
    TimedOut {
        key: String,
        now: BTreeMap<Name, Report>,
    },
    Interrupt,
    Release {
        hand: Name,
        reply: oneshot::Sender<Result<(), NoHand>>,
    },
    Trim {
        keep: Option<u64>,
        reply: oneshot::Sender<()>,
    },
    Switch {
        to: Switch,
        reply: oneshot::Sender<Result<(), Conflict>>,
    },
    End {
        reply: oneshot::Sender<()>,
    },
    Status {
        reply: oneshot::Sender<Status>,
    },
    Follow {
        reply: oneshot::Sender<broadcast::Receiver<Told>>,
    },
}

/// What a mind is doing.
pub(crate) struct Status {
    /// What its history says.
    pub(crate) status: mensor_mind::Status,
    /// The hands connected.
    pub(crate) hands: Vec<Name>,
}

/// What those following a mind are told, in the order it happened.
#[derive(Clone, Debug)]
pub(crate) enum Told {
    /// The history grew.
    Grew,
    /// The model wrote this of a reply that is not stored yet: a
    /// [`Writing`], as JSON.
    Wrote {
        writing: Arc<str>,
        /// The `seen` of the request that wrote it: every item that ends
        /// the request, its reply or the prompt that gave it up, is stored
        /// at this index or after it.
        seen: u64,
        /// Open while the request is the one the mind waits for. It is
        /// shut before the items that end the request are stored, so a
        /// follower that finds it shut, and has told an item from `seen`
        /// on, may have told those items already, and tells nobody this
        /// text.
        live: Arc<Gate>,
    },
}

/// One connection to a hand: its id, and the way to write to it.
pub(crate) struct Link {
    pub(crate) id: u64,
    pub(crate) outbound: mpsc::UnboundedSender<Outgoing>,
}

/// Something a mind's host has for a connected hand.
#[derive(Clone, Debug, PartialEq)]
pub enum Outgoing {
    /// A message for the hand.
    Message(FromMind),
    /// The host is ending the connection, for this reason.
    Close(Refusal),
}

/// The task of one mind that is awake. It holds the mind, and is the only
/// one to change its history.
struct Task {
    name: Name,
    mind: Mind,
    /// What the mind was made with, which its fork children are made with.
    made: Arc<MindSettings>,
    /// What it is told when it is loaded: the host's settings, with its own
    /// over them.
    settings: Settings,
    store: Arc<dyn Store>,
    model: Arc<dyn Model>,
    /// The host, for the day the task leaves it.
    host: Weak<Inner>,
    /// How long the mind stays awake with nothing to stay awake for.
    rest_after: Duration,
    commands: mpsc::UnboundedReceiver<Command>,
    myself: mpsc::WeakUnboundedSender<Command>,
    /// The connection of each hand that is connected.
    links: BTreeMap<Name, Link>,
    /// The request the model is answering now.
    asking: Option<Asked>,
    told: broadcast::Sender<Told>,
    /// Whether the host has stopped.
    stopped: watch::Receiver<bool>,
}

/// What a mind made with `own` is told: `host`'s settings, with each of its
/// own over the host's.
fn settings(host: &Settings, own: &MindSettings) -> Settings {
    Settings {
        own: own.clone().or(&host.own),
        ..host.clone()
    }
}

/// Returns once the host has stopped, or has gone.
pub(crate) async fn stopped(stopped: &mut watch::Receiver<bool>) {
    let _ = stopped.wait_for(|stopped| *stopped).await;
}

/// Runs one call to a store off the runtime's own threads, because a store
/// may wait on a disk.
pub(crate) async fn blocking<T: Send + 'static>(
    call: impl FnOnce() -> Result<T, StoreError> + Send + 'static,
) -> Result<T, StoreError> {
    let done = tokio::task::spawn_blocking(call).await;
    done.unwrap_or_else(|error| Err(StoreError::Backend(format!("a store call died: {error}"))))
}

/// Wakes one mind: starts its task, which loads the end of its history, and
/// gives the way to reach it.
///
/// The task serves commands until the mind has had nothing to stay awake
/// for (no hand, no follower, no model asked) for as long as the host lets
/// it rest, or until its history cannot be read or stored. Either way it
/// then leaves the host's memory, and the next thing that concerns the
/// mind wakes it from its store.
pub(crate) fn spawn(record: &MindRecord, host: &Arc<Inner>) -> mpsc::UnboundedSender<Command> {
    let (sender, commands) = mpsc::unbounded_channel();
    let name = &record.name;
    let settings = settings(&host.config.mind, &record.settings);
    let model = Arc::clone(host.asking(settings.own.model.as_deref()));
    let task = Task {
        name: name.clone(),
        mind: Mind::new(name.clone(), settings.clone()),
        made: record.settings.clone(),
        settings,
        store: Arc::clone(&host.store),
        model,
        host: Arc::downgrade(host),
        rest_after: host.config.rest_after,
        commands,
        myself: sender.downgrade(),
        links: BTreeMap::new(),
        asking: None,
        told: broadcast::Sender::new(TOLD),
        stopped: host.stopped.subscribe(),
    };
    tokio::spawn(task.run());
    sender
}

/// A request the model is answering on a task of its own.
struct Asked {
    /// What it had seen.
    seen: u64,
    /// Stops the task.
    abort: AbortHandle,
    /// Whether what the model writes is still told: shut the moment the
    /// request is given up, before the task stops at its next await, or
    /// answered, before its reply is stored.
    wanted: Arc<Gate>,
}

impl Asked {
    /// Gives the request up: nobody is told more of what it writes, and
    /// the model is asked nothing more for it.
    fn give_up(self) {
        self.wanted.shut();
        self.abort.abort();
    }
}

/// Lets through what a request writes until it is given up. Shutting it
/// waits for anything going through, so nothing goes through after it is
/// shut: the model may write on another thread while the mind gives the
/// request up, and what it wrote must not reach anyone after the reply that
/// replaced it.
pub(crate) struct Gate(Mutex<bool>);

impl std::fmt::Debug for Gate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("Gate").field(&self.is_open()).finish()
    }
}

impl Gate {
    fn open() -> Self {
        Self(Mutex::new(true))
    }

    /// Runs `pass`, if the gate is open, before it can be shut.
    fn pass(&self, pass: impl FnOnce()) {
        let open = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if *open {
            pass();
        }
    }

    /// Shuts the gate, once anything going through has gone through.
    fn shut(&self) {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = false;
    }

    /// Whether the gate is still open.
    pub(crate) fn is_open(&self) -> bool {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Task {
    async fn run(mut self) {
        let served = self.serve().await;
        // A model still answering answers nobody.
        if let Some(asking) = self.asking.take() {
            asking.give_up();
        }
        if let Err(error) = served {
            tracing::error!(mind = %self.name, %error, "the mind stopped: its history could not be read or stored");
            // Whoever asks next wakes the mind from what is stored.
            if let Some(host) = self.host.upgrade()
                && let Some(slot) = host.minds.lock().await.get_mut(&self.name)
            {
                slot.awake = None;
            }
        }
    }

    async fn serve(&mut self) -> Result<(), StoreError> {
        let (store, name) = (Arc::clone(&self.store), self.name.clone());
        let (from, items) = blocking(move || store.tail(&name)).await?;
        self.mind = Mind::load(self.name.clone(), from, items, self.settings.clone());
        self.ask_switched();
        let outputs = self.mind.start();
        self.perform(outputs).await?;
        loop {
            // A follower that leaves sends no command, so whether the mind
            // may rest is asked again each time it has had none for a while.
            let command = tokio::select! {
                received = timeout(self.rest_after, self.commands.recv()) => match received {
                    Ok(command) => command,
                    Err(_) if self.idle() && self.rest().await => return Ok(()),
                    Err(_) => continue,
                },
                () = stopped(&mut self.stopped) => return Ok(()),
            };
            let Some(command) = command else {
                return Ok(());
            };
            self.handle(command).await?;
        }
    }

    /// Whether nothing keeps the mind awake: no hand, no model asked and
    /// nobody following it.
    fn idle(&self) -> bool {
        self.links.is_empty() && self.asking.is_none() && self.told.receiver_count() == 0
    }

    /// Leaves the host's memory, unless someone is on their way here.
    /// `true` when the task is to end.
    ///
    /// A way to reach this task is handed out only under the lock taken
    /// here. So when the host holds the only one and nothing is queued,
    /// nobody can send to it after it has gone.
    async fn rest(&mut self) -> bool {
        let Some(host) = self.host.upgrade() else {
            return true;
        };
        let mut minds = host.minds.lock().await;
        if self.commands.sender_strong_count() > 1 || !self.commands.is_empty() {
            return false;
        }
        if let Some(slot) = minds.get_mut(&self.name) {
            slot.awake = None;
        }
        tracing::debug!(mind = %self.name, "the mind rests");
        true
    }

    async fn handle(&mut self, command: Command) -> Result<(), StoreError> {
        match command {
            Command::Prompt {
                key,
                text,
                from,
                reply,
            } => {
                // The mind knows the keys of the items it holds. One from
                // before them is in the store.
                let earlier = match &key {
                    Some(key) if self.mind.starts_at() > 0 => {
                        let (store, name, key) =
                            (Arc::clone(&self.store), self.name.clone(), key.clone());
                        blocking(move || store.prompt(&name, &key)).await?
                    }
                    _ => None,
                };
                match self.mind.prompt(key, text, from, earlier.as_deref()) {
                    Ok(prompted) => {
                        self.perform(prompted.outputs).await?;
                        let _ = reply.send(Ok(prompted.existing));
                    }
                    Err(conflict) => {
                        let _ = reply.send(Err(conflict));
                    }
                }
            }
            Command::Attach { hello, link } => self.attach(&hello, link).await?,
            Command::FromHand {
                hand,
                link,
                message,
            } if self.is_current(&hand, link) => self.heard(hand, message).await?,
            Command::Detached { hand, link } if self.is_current(&hand, link) => {
                tracing::info!(mind = %self.name, %hand, "a hand detached");
                self.links.remove(&hand);
                self.mind.detach(&hand);
            }
            Command::FromHand { .. } | Command::Detached { .. } => {}
            Command::Model { seen, result } => {
                // Shut before the reply is stored: a follower that has told
                // the step tells none of the text that came before it.
                if let Some(answered) = self.asking.take_if(|asked| asked.seen == seen) {
                    answered.wanted.shut();
                }
                let outputs = match result {
                    Ok(reply) => self.mind.replied(seen, reply),
                    Err(error) => {
                        let told = self.mind.tidy_error(&error.message);
                        tracing::warn!(mind = %self.name, error = %told, "the model could not be asked");
                        self.mind.failed(seen, &error)
                    }
                };
                self.perform(outputs).await?;
            }
            Command::Told { key, result } => {
                let outputs = self.mind.told(&key, result);
                self.perform(outputs).await?;
            }
            Command::Rested { key, mind, report } => {
                let outputs = self.mind.rested(&key, &mind, report);
                self.perform(outputs).await?;
            }
            Command::TimedOut { key, now } => {
                let outputs = self.mind.timed_out(&key, now);
                self.perform(outputs).await?;
            }
            Command::Interrupt => {
                let outputs = self.mind.interrupt();
                self.stop_turn(outputs, "the turn was interrupted").await?;
            }
            Command::End { reply } => {
                let outputs = self.mind.end();
                self.stop_turn(outputs, "the mind ended").await?;
                let _ = reply.send(());
            }
            Command::Release { hand, reply } => match self.mind.release(&hand) {
                Ok(outputs) => {
                    tracing::info!(mind = %self.name, %hand, "a hand was released");
                    self.perform(outputs).await?;
                    let _ = reply.send(Ok(()));
                }
                Err(error) => {
                    let _ = reply.send(Err(error));
                }
            },
            Command::Trim { keep, reply } => self.trim(keep, reply).await?,
            Command::Switch { to, reply } => self.switch(to, reply).await?,
            Command::Status { reply } => {
                let _ = reply.send(Status {
                    status: self.mind.status_now(),
                    hands: self.mind.connected(),
                });
            }
            Command::Follow { reply } => {
                let _ = reply.send(self.told.subscribe());
            }
        }
        Ok(())
    }

    /// Leaves older results out of the mind's requests from now on, and says
    /// so on `reply` once the trim is stored.
    async fn trim(
        &mut self,
        keep: Option<u64>,
        reply: oneshot::Sender<()>,
    ) -> Result<(), StoreError> {
        let outputs = self.mind.trim(keep);
        if !outputs.is_empty() {
            tracing::info!(mind = %self.name, "older results were trimmed");
        }
        self.perform(outputs).await?;
        let _ = reply.send(());
        Ok(())
    }

    /// Has the mind ask `to`'s model from its next request on, and says so
    /// on `reply` once the switch is stored.
    async fn switch(
        &mut self,
        to: Switch,
        reply: oneshot::Sender<Result<(), Conflict>>,
    ) -> Result<(), StoreError> {
        let outputs = match self.mind.switch(to) {
            Ok(outputs) => outputs,
            Err(conflict) => {
                let _ = reply.send(Err(conflict));
                return Ok(());
            }
        };
        if !outputs.is_empty() {
            tracing::info!(mind = %self.name, model = ?self.mind.switched(), "the mind asks another model");
        }
        self.perform(outputs).await?;
        self.ask_switched();
        let _ = reply.send(Ok(()));
        Ok(())
    }

    /// Asks with the model a switch has the mind ask, if one does: its own
    /// API's.
    fn ask_switched(&mut self) {
        if let (Some(to), Some(host)) = (self.mind.switched(), self.host.upgrade()) {
            self.model = Arc::clone(host.asking(Some(&to.model)));
        }
    }

    /// Performs what stopping the mind's turn gave, saying `what` happened
    /// if anything did. The model's request is given up, so its answer is
    /// not paid for in full: one that lands anyway is one the mind drops.
    async fn stop_turn(&mut self, outputs: Vec<Output>, what: &str) -> Result<(), StoreError> {
        if !outputs.is_empty() {
            tracing::info!(mind = %self.name, what, "the turn stopped");
        }
        if let Some(asking) = self.asking.take() {
            asking.give_up();
        }
        self.perform(outputs).await
    }

    /// Joins a hand that said hello, or turns it away.
    async fn attach(&mut self, hello: &Hello, link: Link) -> Result<(), StoreError> {
        let hand = hello.hand.clone();
        match self.mind.attach(hello) {
            Ok(outputs) => {
                if let Some(old) = self.links.insert(hand.clone(), link) {
                    let _ = old.outbound.send(Outgoing::Close(Refusal::Replaced));
                }
                tracing::info!(mind = %self.name, %hand, boot = %hello.boot, last_id = hello.last_id, "a hand attached");
                self.perform(outputs).await
            }
            Err(refusal) => {
                tracing::info!(mind = %self.name, %hand, reason = refusal.reason(), "a hand was refused");
                let _ = link.outbound.send(Outgoing::Close(refusal));
                Ok(())
            }
        }
    }

    /// Takes a message from a connected hand.
    async fn heard(&mut self, hand: Name, message: FromHand) -> Result<(), StoreError> {
        match message {
            FromHand::Result(result) => {
                let outputs = self.mind.result(&hand, result);
                self.perform(outputs).await?;
            }
            FromHand::Refused(refused) => {
                tracing::warn!(mind = %self.name, %hand, call = refused.id, reason = %refused.reason, "a hand refused a call");
                self.drop_link(&hand, Refusal::Protocol);
            }
            FromHand::Hello(_) => self.drop_link(&hand, Refusal::Protocol),
        }
        Ok(())
    }

    fn is_current(&self, hand: &Name, link: u64) -> bool {
        self.links
            .get(hand)
            .is_some_and(|current| current.id == link)
    }

    /// Ends a hand's connection, closing it with `refusal`.
    fn drop_link(&mut self, hand: &Name, refusal: Refusal) {
        if let Some(link) = self.links.remove(hand) {
            let _ = link.outbound.send(Outgoing::Close(refusal));
        }
        self.mind.detach(hand);
    }

    /// Performs a mind's outputs in order. Items are stored, and children
    /// made, before the output that follows them is performed. A mind that
    /// is then at rest tells those that wait for it.
    async fn perform(&mut self, outputs: Vec<Output>) -> Result<(), StoreError> {
        self.carry_out(outputs).await?;
        if let Some(host) = self.host.upgrade().map(Host::from)
            && host.is_watched(&self.name)
            && let Some(report) = self.mind.report()
        {
            host.rested(&self.name, &report);
        }
        Ok(())
    }

    async fn carry_out(&mut self, outputs: Vec<Output>) -> Result<(), StoreError> {
        let mut items = Vec::new();
        for output in outputs {
            match output {
                Output::Append(item) => items.push(item),
                Output::Send { hand, message } => {
                    self.store(&mut items).await?;
                    if let Some(link) = self.links.get(&hand) {
                        let _ = link.outbound.send(Outgoing::Message(message));
                    }
                }
                Output::Close { hand, refusal } => {
                    self.store(&mut items).await?;
                    if let Some(link) = self.links.remove(&hand) {
                        let _ = link.outbound.send(Outgoing::Close(refusal));
                    }
                }
                Output::Fork(fork) => {
                    self.store(&mut items).await?;
                    self.fork(fork).await?;
                }
                Output::Ask(request) => {
                    self.store(&mut items).await?;
                    self.ask(request);
                }
                // Given up at once, before the items that come with it are
                // stored: nothing the request writes is told after them.
                Output::Abandon { seen } => {
                    if let Some(asking) = self.asking.take_if(|asked| asked.seen == seen) {
                        asking.give_up();
                    }
                }
                Output::Tell { to, key, text } => {
                    self.store(&mut items).await?;
                    self.tell(to, key, text);
                }
                Output::Watch {
                    key,
                    minds,
                    timeout,
                } => {
                    self.store(&mut items).await?;
                    if let Some(host) = self.host.upgrade() {
                        Host::from(host).watch(&self.name, key, &minds, timeout);
                    }
                }
                Output::Unwatch { key } => {
                    self.store(&mut items).await?;
                    if let Some(host) = self.host.upgrade() {
                        Host::from(host).unwatch(&self.name, &key);
                    }
                }
            }
        }
        self.store(&mut items).await
    }

    /// Makes a child mind, in one write with its first items, and adds it
    /// to the host's minds, resting. A child the store already has with
    /// this record was made before a stop, and is the one made.
    async fn fork(&mut self, fork: Fork) -> Result<(), StoreError> {
        let Fork {
            name,
            parent,
            inherited,
            items,
        } = fork;
        let record = MindRecord {
            name: name.clone(),
            origin: Origin::Fork { parent, inherited },
            settings: self.made.clone(),
        };
        let (store, made) = (Arc::clone(&self.store), record.clone());
        blocking(move || store.create(&made, &items)).await?;
        tracing::info!(mind = %self.name, child = %name, inherited, "a child mind was made");
        if let Some(host) = self.host.upgrade() {
            let mut minds = host.minds.lock().await;
            minds.entry(name).or_insert(Slot {
                record,
                awake: None,
            });
        }
        Ok(())
    }

    /// Appends `items` to the history, and returns once they are stored.
    async fn store(&mut self, items: &mut Vec<Item>) -> Result<(), StoreError> {
        if items.is_empty() {
            return Ok(());
        }
        let items = std::mem::take(items);
        let (store, name) = (Arc::clone(&self.store), self.name.clone());
        blocking(move || store.append(&name, &items)).await?;
        let _ = self.told.send(Told::Grew);
        Ok(())
    }

    /// Says a message to another mind on a task of its own: the two may be
    /// telling each other at once.
    fn tell(&self, to: Name, key: String, text: String) {
        let Some(host) = self.host.upgrade() else {
            return;
        };
        let (host, from, myself) = (Host::from(host), self.name.clone(), self.myself.clone());
        tokio::spawn(async move {
            let result = host.say(&to, Some(key.clone()), text, Some(from)).await;
            let result = result.map(|_| ()).map_err(|error| match error {
                HostError::Conflict(Conflict::Ended(mind)) => Untold::Ended(mind),
                other => Untold::Failed(other.to_string()),
            });
            if let Some(commands) = myself.upgrade() {
                let _ = commands.send(Command::Told { key, result });
            }
        });
    }

    /// Asks the model on a task of its own. Those following the mind are
    /// told what it writes, unless it writes a summary, which is no reply.
    fn ask(&mut self, request: ModelRequest) {
        let model = Arc::clone(&self.model);
        let myself = self.myself.clone();
        let (told, quiet) = (self.told.clone(), request.text_only);
        let wanted = Arc::new(Gate::open());
        let gate = Arc::clone(&wanted);
        let seen = request.seen;
        let wrote = move |at: u64, text: &str| {
            if quiet || told.receiver_count() == 0 {
                return;
            }
            // Checked and told together: once the request is given up,
            // nothing it wrote is told, however long telling takes.
            gate.pass(|| {
                if let Ok(writing) = serde_json::to_string(&Writing { at, text }) {
                    let live = Arc::clone(&gate);
                    let _ = told.send(Told::Wrote {
                        writing: writing.into(),
                        seen,
                        live,
                    });
                }
            });
        };
        let asking = tokio::spawn(async move {
            let result = model.call(request, Box::new(wrote)).await;
            if let Some(commands) = myself.upgrade() {
                let _ = commands.send(Command::Model { seen, result });
            }
        });
        let asked = Asked {
            seen,
            abort: asking.abort_handle(),
            wanted,
        };
        // The mind abandons a request before it asks another, so none is
        // left here; one that is answers nobody.
        if let Some(superseded) = self.asking.replace(asked) {
            superseded.give_up();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;
    use std::time::Duration;

    use super::*;

    /// What a request writes while it is given up goes out before the
    /// giving up ends, or not at all: never after it.
    #[test]
    fn nothing_passes_a_gate_after_it_is_shut() {
        let gate = Arc::new(Gate::open());
        let (log, events) = mpsc::channel();
        let (inside, entered) = mpsc::channel();
        let (shut_tx, shut) = mpsc::channel();

        let writer = {
            let (gate, log) = (Arc::clone(&gate), log.clone());
            std::thread::spawn(move || {
                gate.pass(|| {
                    inside.send(()).unwrap();
                    // Taking long to tell: the request is given up
                    // meanwhile. A gate that let this through unguarded
                    // would see the shutting end first.
                    let _ = shut.recv_timeout(Duration::from_millis(300));
                    log.send("told").unwrap();
                });
            })
        };
        entered.recv().unwrap();
        let shutter = {
            let gate = Arc::clone(&gate);
            std::thread::spawn(move || {
                gate.shut();
                log.send("shut").unwrap();
                let _ = shut_tx.send(());
            })
        };
        writer.join().unwrap();
        shutter.join().unwrap();
        let order: Vec<&str> = events.try_iter().collect();
        assert_eq!(order, ["told", "shut"]);

        let (late, heard) = mpsc::channel();
        gate.pass(|| late.send(()).unwrap());
        assert!(
            heard.try_recv().is_err(),
            "a shut gate lets nothing through"
        );
    }
}
