use std::cell::RefCell;
use std::collections::VecDeque;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use mensor_hand::{Capabilities, Core, Effect, Limits};
use mensor_mind::{
    Conflict, Item, Mind, MindRecord, MindSettings, ModelError, ModelReply, ModelRequest, NoHand,
    Output, Settings, State, Status,
};
use mensor_protocol::{
    Call, CallId, CallResult, CapabilityDecl, FromHand, FromMind, Hello, Name, Refusal, Reply,
};

use crate::{Storage, StorageError, Stored};

/// The name of the hand an object holds.
pub const LOCAL: &str = "local";

/// The record of a mind named `name` and made with `made`.
fn recorded(name: &Name, made: MindSettings) -> MindRecord {
    MindRecord {
        settings: Arc::new(made),
        ..MindRecord::root(name.clone())
    }
}

/// What the mind of `record` is told: a host's `settings`, with each of its own
/// over the host's.
fn told(settings: Settings, record: &MindRecord) -> Settings {
    Settings {
        own: MindSettings::clone(&record.settings).or(&settings.own),
        ..settings
    }
}

fn local() -> Name {
    Name::new(LOCAL).expect("local is a name")
}

/// A language model an object asks.
///
/// A model retries what is worth retrying itself, for a while. An error
/// that may pass has the mind [wait](Object::retrying) and ask again; any
/// other ends its turn until the next prompt. An error is kept as it is, so
/// it holds no image the request did ([`mensor_mind::tidy_error`]).
pub trait Model {
    /// Asks the model once.
    fn ask(&self, request: &ModelRequest) -> impl Future<Output = Result<ModelReply, ModelError>>;
}

/// The most bytes of output or error, as it is written, an object takes in one
/// result: what a message holds beside its images. The model is sent it again
/// at each step, from an object with little memory.
pub const MAX_OUTPUT: usize = 1024 * 1024;

/// `result`, or one that says it was too long.
fn bounded(result: CallResult) -> CallResult {
    let long = match &result.reply {
        Reply::Output(output) | Reply::Shown { output, .. } => output.to_string().len(),
        Reply::Error(error) => error.len(),
    };
    if long <= MAX_OUTPUT {
        return result;
    }
    let error = format!("the result was {long} bytes, more than the {MAX_OUTPUT} this mind takes");
    CallResult {
        reply: Reply::Error(error),
        ..result
    }
}

/// One piece of work an object has for its host.
#[derive(Clone, Debug, PartialEq)]
pub enum Work {
    /// Ask the model, and answer with [`Object::replied`].
    Ask(ModelRequest),
    /// Run this call on the hand's capabilities, and answer with
    /// [`Object::finished`].
    Call(Call),
}

/// What an object has for a hand that dialled in, to send on its connection.
#[derive(Clone, Debug, PartialEq)]
pub enum Outgoing {
    /// Send this.
    Message(FromMind),
    /// End the connection with this refusal.
    Close(Refusal),
}

/// Why a prompt was not taken.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum PromptError {
    /// Another prompt already has this key, with other text.
    #[error(transparent)]
    Conflict(#[from] Conflict),
    /// The prompt could not be stored.
    #[error(transparent)]
    Storage(#[from] StorageError),
}

/// A mind and a hand in one place: the mind, what its hand remembers, and
/// the storage that holds both. The hand is named [`LOCAL`], and the mind has
/// the object's name.
///
/// Other hands may [dial in](Object::attach). What the mind sends them waits
/// in [`Object::outgoing`]: a host takes it after each call that may add to
/// it. A connection that ended is [told](Object::detach) as it ends, and one
/// that is open as the object is opened again is named then.
#[derive(Debug)]
pub struct Object<S> {
    mind: Mind,
    record: MindRecord,
    hand: Core,
    declared: Vec<CapabilityDecl>,
    storage: S,
    work: VecDeque<Work>,
    /// The `seen` of the request the host took and has not answered for,
    /// while the mind still wants its answer.
    doing: Option<u64>,
    /// Whether the mind gave up the request the host took last.
    abandoned: bool,
    /// The failure the mind last said it waits out, and for how long.
    retry: Option<(u64, Duration)>,
    outgoing: Vec<(Name, Outgoing)>,
}

impl<S: Storage> Object<S> {
    /// Opens the object stored in `storage`. `None` when nothing is stored
    /// there: no mind has started.
    ///
    /// An object that is opened again is the same hand, with everything it
    /// remembered. Calls it was running when it stopped are lost, and the
    /// mind is told so. `declared` is what the hand can do now, and
    /// `settings` what a mind is told but for what it was made with. `connected` are the hands that dialled
    /// in whose connections stayed open since the object was last in memory,
    /// and carried all it gave its host for them, each with the `last_id` of
    /// its hello.
    pub fn open(
        declared: Vec<CapabilityDecl>,
        connected: &[(Name, CallId)],
        settings: Settings,
        mut storage: S,
    ) -> Result<Option<Self>, StorageError> {
        let Stored {
            from,
            items,
            hand,
            made,
        } = storage.load()?;
        let Some(mut hand) = hand else {
            return Ok(None);
        };
        if !hand.interrupted().is_empty() {
            storage.keep(&hand)?;
        }
        let record = recorded(hand.mind(), made);
        let settings = told(settings, &record);
        let mut mind = Mind::load(record.name.clone(), from, items, settings);
        for (hand, last_id) in connected {
            mind.resume(hand, *last_id);
        }
        Self::settled(mind, record, hand, declared, storage).map(Some)
    }

    /// Starts an object named `name` in `storage`, which holds none, its mind made
    /// with `made`: each setting it leaves out is that of `settings`, as
    /// [`open`](Self::open) is given it. `boot` is a random string.
    pub fn start(
        name: Name,
        boot: String,
        made: MindSettings,
        declared: Vec<CapabilityDecl>,
        settings: Settings,
        mut storage: S,
    ) -> Result<Self, StorageError> {
        let hand = Core::new(name.clone(), local(), boot, Limits::default());
        storage.start(&hand, &made)?;
        let record = recorded(&name, made);
        let mind = Mind::new(name, told(settings, &record));
        Self::settled(mind, record, hand, declared, storage)
    }

    fn settled(
        mind: Mind,
        record: MindRecord,
        hand: Core,
        declared: Vec<CapabilityDecl>,
        storage: S,
    ) -> Result<Self, StorageError> {
        let mut object = Self {
            mind,
            record,
            hand,
            declared,
            storage,
            work: VecDeque::new(),
            doing: None,
            abandoned: false,
            retry: None,
            outgoing: Vec::new(),
        };
        object.settle()?;
        Ok(object)
    }

    /// The mind's name.
    pub fn name(&self) -> &Name {
        &self.record.name
    }

    /// The mind, and the settings it was made with.
    pub fn record(&self) -> &MindRecord {
        &self.record
    }

    /// How many items the history holds.
    pub fn length(&self) -> u64 {
        self.mind.length()
    }

    /// The history from index `from`, `limit` items of it at the most, its
    /// images without their data, which [`item`](Self::item) gives. It is read
    /// from the storage: the object holds only its end.
    pub fn read(&self, from: u64, limit: usize) -> Result<Vec<Item>, StorageError> {
        self.storage.read(from, limit)
    }

    /// The item of the history at index `at`, whole, if it has one.
    pub fn item(&self, at: u64) -> Result<Option<Item>, StorageError> {
        self.storage.item(at)
    }

    /// What the mind is doing.
    pub fn state(&self) -> State {
        self.mind.state()
    }

    /// What the mind is doing, as its history tells it.
    pub fn status(&self) -> Status {
        self.mind.status_now()
    }

    /// The hands that are connected, the object's own among them.
    pub fn connected(&self) -> Vec<Name> {
        self.mind.connected()
    }

    /// A hand that dialled in says hello. Refused, its connection ends. One
    /// under the name of the object's own hand is, as that one is always
    /// connected.
    pub fn attach(&mut self, mut hello: Hello) -> Result<Result<(), Refusal>, StorageError> {
        if hello.hand.as_str() == LOCAL {
            return Ok(Err(Refusal::Replaced));
        }
        hello.held = hello.held.into_iter().map(bounded).collect();
        match self.mind.attach(&hello) {
            Ok(outputs) => self.perform(outputs).map(Ok),
            Err(refusal) => Ok(Err(refusal)),
        }
    }

    /// The connection of a hand that dialled in has ended.
    pub fn detach(&mut self, hand: &Name) {
        self.mind.detach(hand);
    }

    /// Takes a result from a hand that dialled in. One of over
    /// [`MAX_OUTPUT`] beside its images is an error that says so.
    pub fn result(&mut self, hand: &Name, result: CallResult) -> Result<(), StorageError> {
        let outputs = self.mind.result(hand, bounded(result));
        self.perform(outputs)
    }

    /// Lets a hand that dialled in go, as [`Mind::release`] does.
    pub fn release(&mut self, hand: &Name) -> Result<Result<(), NoHand>, StorageError> {
        if hand.as_str() == LOCAL {
            return Ok(Err(NoHand(hand.clone())));
        }
        match self.mind.release(hand) {
            Ok(outputs) => self.perform(outputs).map(Ok),
            Err(none) => Ok(Err(none)),
        }
    }

    /// Takes what is to be sent to the hands that dialled in, in order. All
    /// it follows from is stored.
    pub fn outgoing(&mut self) -> Vec<(Name, Outgoing)> {
        std::mem::take(&mut self.outgoing)
    }

    /// How long the mind waits after its model failed in a way that may
    /// pass, before it asks again, while it does. Once that has passed, the
    /// host calls [`Object::retry`]. An object opened mid-wait waits the
    /// whole time again.
    pub fn retrying(&self) -> Option<Duration> {
        let waits = self.mind.state() == State::Retrying;
        self.retry.filter(|_| waits).map(|(_, after)| after)
    }

    /// The mind's wait after its model failed is over: it asks again. One
    /// that no longer waits does nothing.
    pub fn retry(&mut self) -> Result<(), StorageError> {
        let Some((at, _)) = self.retry.take() else {
            return Ok(());
        };
        let outputs = self.mind.retry(at);
        self.perform(outputs)
    }

    /// Whether [`Object::take`] has work to give.
    pub fn has_work(&self) -> bool {
        !self.work.is_empty()
    }

    /// Says something to the mind. `true` when the history already held this
    /// prompt under its key, so nothing was added.
    ///
    /// Mid-turn, a prompt gives up the request the model is answering: one
    /// the host has not taken is dropped, and one it has is
    /// [abandoned](Object::abandoned). Calls the host has not taken are
    /// dropped and never run.
    pub fn prompt(&mut self, key: Option<String>, text: String) -> Result<bool, PromptError> {
        // The mind knows the keys of the items it holds. One from before
        // them is in the storage.
        let earlier = match &key {
            Some(key) if self.mind.starts_at() > 0 => self.storage.prompt(key)?,
            _ => None,
        };
        let prompted = self.mind.prompt(key, text, None, earlier.as_deref())?;
        self.perform(prompted.outputs)?;
        if !prompted.existing {
            self.withdraw()?;
        }
        Ok(prompted.existing)
    }

    /// Drops the calls the host has not taken that a prompt mid-turn
    /// overtook: they never start, and the mind is told so.
    fn withdraw(&mut self) -> Result<(), StorageError> {
        let queued: Vec<CallId> = self
            .work
            .iter()
            .filter_map(|work| match work {
                Work::Call(call) => Some(call.id),
                Work::Ask(_) => None,
            })
            .collect();
        for id in queued {
            let Some(outputs) = self.mind.withdraw(&local(), id) else {
                continue;
            };
            self.work
                .retain(|work| !matches!(work, Work::Call(call) if call.id == id));
            // The hand let go of the call as one that ended; the mind acks
            // it, so the hand forgets it, and stores that it did not run.
            self.hand.finished(id, Reply::Error("withdrawn".into()));
            self.storage.keep(&self.hand)?;
            self.perform(outputs)?;
        }
        Ok(())
    }

    /// Whether the model's answer to the request that carried `seen` is
    /// still wanted: the host took it, and the mind has neither had its
    /// answer nor given it up. Nobody is told what a request that is not
    /// writes.
    pub fn wants(&self, seen: u64) -> bool {
        self.doing == Some(seen)
    }

    /// Whether the request the host took answers nobody now: a prompt or
    /// an interrupt gave it up. The host may stop asking it.
    pub fn abandoned(&self) -> bool {
        self.abandoned
    }

    /// Stops the turn, as [`Mind::interrupt`] does. Work the host has not
    /// taken is dropped. Work it is doing ends unheard: what it reports
    /// afterwards changes nothing, so a host may stop waiting for it.
    pub fn interrupt(&mut self) -> Result<(), StorageError> {
        let outputs = self.mind.interrupt();
        self.perform(outputs)
    }

    /// Ends the mind, as [`Mind::end`] does: every hand is let go, the object's
    /// own too, and what the host is doing ends unheard. A mind that has ended
    /// is left as it is.
    pub fn end(&mut self) -> Result<(), StorageError> {
        let mut outputs = self.mind.end();
        // Stored as one, so that no mind is left that lives on without its hands.
        outputs.sort_by_key(|output| !matches!(output, Output::Append(_)));
        self.perform(outputs)
    }

    /// Deletes a mind that has ended, all but its name, which nothing takes
    /// again: `false`, with nothing deleted, when it has not ended. The storage
    /// then holds an ended mind of one item, and the host lets this object go
    /// and [opens](Self::open) that one. `boot` is a new random string.
    pub fn delete(&mut self, boot: String) -> Result<bool, StorageError> {
        if self.state() != State::Ended {
            return Ok(false);
        }
        let hand = Core::new(self.name().clone(), local(), boot, Limits::default());
        self.storage.clear(&hand)?;
        Ok(true)
    }

    /// Takes the next piece of work. The host does it and reports how it
    /// ended. Work a host takes and never reports is settled when the object
    /// is next opened.
    pub fn take(&mut self) -> Option<Work> {
        let work = self.work.pop_front();
        self.doing = match &work {
            Some(Work::Ask(request)) => Some(request.seen),
            Some(Work::Call(_)) | None => None,
        };
        self.abandoned = false;
        work
    }

    /// Reports the model's answer to the request that carried `seen`.
    pub fn replied(
        &mut self,
        seen: u64,
        answer: Result<ModelReply, ModelError>,
    ) -> Result<(), StorageError> {
        self.doing.take_if(|doing| *doing == seen);
        let outputs = match answer {
            Ok(reply) => self.mind.replied(seen, reply),
            Err(error) => self.mind.failed(seen, &error),
        };
        self.perform(outputs)
    }

    /// Reports how a call ended.
    pub fn finished(&mut self, id: CallId, reply: Reply) -> Result<(), StorageError> {
        let Some(result) = self.hand.finished(id, reply) else {
            return Ok(());
        };
        let outputs = self.mind.result(&local(), result);
        self.perform(outputs)
    }

    /// The hand says hello, and the mind settles every call it waits on.
    /// The object's own hand is refused only by a mind that has ended.
    fn settle(&mut self) -> Result<(), StorageError> {
        let hello = self.hand.hello(self.declared.clone());
        let outputs = self.mind.attach(&hello).unwrap_or_default();
        self.perform(outputs)
    }

    /// Performs a mind's outputs in order. Items are stored before the
    /// output that follows them is performed.
    fn perform(&mut self, outputs: Vec<Output>) -> Result<(), StorageError> {
        let mut items = Vec::new();
        let mut refused = false;
        let mut cancelled = Vec::new();
        for output in outputs {
            match output {
                Output::Append(item) => items.push(item),
                Output::Send { hand, message } if hand.as_str() != LOCAL => {
                    self.store(&mut items)?;
                    self.outgoing.push((hand, Outgoing::Message(message)));
                }
                Output::Send { .. } if refused => {}
                Output::Send { message, .. } => {
                    self.store(&mut items)?;
                    refused = self.deliver(message, &mut cancelled)?;
                }
                // The mind ended, and what its own hand was to do goes undone.
                Output::Close { hand, .. } if hand.as_str() == LOCAL => self.work.clear(),
                Output::Close { hand, refusal } => {
                    self.store(&mut items)?;
                    self.outgoing.push((hand, Outgoing::Close(refusal)));
                }
                Output::Ask(request) => {
                    self.store(&mut items)?;
                    self.work.push_back(Work::Ask(request));
                }
                // A request the host has not taken is dropped. One it is
                // asking is [abandoned](Object::abandoned).
                Output::Abandon { seen } => {
                    self.work
                        .retain(|work| !matches!(work, Work::Ask(request) if request.seen == seen));
                    if self.doing.take_if(|doing| *doing == seen).is_some() {
                        self.abandoned = true;
                    }
                }
                Output::Retry { at, after } => {
                    self.store(&mut items)?;
                    self.retry = Some((at, after));
                }
                // The mind is offered none of its own tools, so it forks nothing,
                // and has no parent or children to talk to or end.
                Output::Fork(_)
                | Output::Tell { .. }
                | Output::Watch { .. }
                | Output::Unwatch { .. }
                | Output::End { .. } => {}
            }
        }
        self.store(&mut items)?;
        for id in cancelled {
            // A call the host has not taken never starts. One it is running
            // is answered for here, and its own report is dropped.
            self.work
                .retain(|work| !matches!(work, Work::Call(call) if call.id == id));
            self.finished(id, Reply::Error("cancelled".into()))?;
        }
        if refused {
            // What a dropped connection does between a server and a remote
            // hand: the two say hello again, and the call the hand would not
            // start settles as one it may have run.
            self.mind.detach(&local());
            self.settle()?;
        }
        Ok(())
    }

    /// Hands the hand one message from the mind. `true` when the hand
    /// refused it. The calls it is told to stop join `cancelled`.
    fn deliver(
        &mut self,
        message: FromMind,
        cancelled: &mut Vec<CallId>,
    ) -> Result<bool, StorageError> {
        let mut refused = false;
        for effect in self.hand.receive(message) {
            match effect {
                Effect::Start(call) => self.work.push_back(Work::Call(call)),
                Effect::Cancel(id) => cancelled.push(id),
                Effect::Send(FromHand::Refused(_)) => refused = true,
                // A hand's other messages are reported through `finished`
                // and `settle`.
                Effect::Send(_) => {}
            }
        }
        self.storage.keep(&self.hand)?;
        Ok(refused)
    }

    fn store(&mut self, items: &mut Vec<Item>) -> Result<(), StorageError> {
        if items.is_empty() {
            return Ok(());
        }
        self.storage.append(items)?;
        items.clear();
        Ok(())
    }
}

/// Does one piece of an object's work: asks the model once, or runs one
/// call. `false` when there was nothing to do.
///
/// The object is borrowed only between the awaits, so its host may prompt
/// it, or read it, while the model or a capability is working.
pub async fn step<S: Storage, M: Model>(
    object: &RefCell<Object<S>>,
    capabilities: &Capabilities,
    model: &M,
) -> Result<bool, StorageError> {
    let Some(work) = object.borrow_mut().take() else {
        return Ok(false);
    };
    match work {
        Work::Ask(request) => {
            let answer = model.ask(&request).await;
            object.borrow_mut().replied(request.seen, answer)?;
        }
        Work::Call(call) => {
            let reply = match capabilities.get(&call.capability) {
                Some(capability) => capability.call(&call.operation, call.input).await,
                None => Reply::Error(format!(
                    "this hand has no capability named {}",
                    call.capability
                )),
            };
            object.borrow_mut().finished(call.id, reply)?;
        }
    }
    Ok(true)
}
