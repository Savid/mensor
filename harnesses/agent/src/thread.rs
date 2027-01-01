//! One thread, as its agent's hooks tell of it. They decide what it does. Where they leave a turn open, though the agent's
//! window says that it waits for a prompt and goes on saying so, the turn has ended without an answer.

use std::collections::{BTreeMap, VecDeque};
use std::fmt::Write as _;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use harness_kit::reply::{cap, clip};
use jiff::{Timestamp, ZonedDateTime};
use serde::Serialize;
use serde_json::{Value, json};

use crate::agent::{
    Agent, Call, Did, Does, Done, Event, Failed, Heard, Left, Options, Shown, WithHelper,
};
use crate::helpers::{Helper, Helpers};
use crate::questions::{self, Answer, Open, Questions};
use crate::record::Record;
use crate::reset;
use crate::terminal::{Screen, Terminal};

/// The most bytes of a step's input or result, where a few steps are told of.
pub(crate) const CUT: usize = 300;
/// Of how many things that a turn left at work a reply tells.
pub(crate) const LEFT: usize = 20;
/// The most files that a step names.
const FILES: usize = 100;
/// The most characters of a text in the record.
const WHOLE: usize = 30_000;
/// What became of a question that was open then.
const ITS_TURN_ENDED: &str = "the turn it was asked in has ended";
/// How often its window is looked at, and how long its hooks may be behind that.
pub(crate) const WATCH: Duration = Duration::from_secs(3);
/// How long a helper's report may take to wake the thread it is for.
const REPORT: Duration = Duration::from_secs(10);
/// How long after a usage limit that its agent said would be over by then it is tried again, as the limit may last a little
/// longer, and how often.
const AGAIN: Duration = Duration::from_mins(10);
const TRIES: usize = 2;
/// So many messages that an agent may have missed are told whole.
const LATE: usize = 5;
/// What a thread is told once its usage limit is over.
pub(crate) const GO_ON: &str =
    "Go on with what you were doing: a usage limit had stopped you, and it is over.";
/// The most of a turn's last steps that are kept beside the record.
pub(crate) const STEPS: usize = 50;

/// What a thread does, or how it came to rest, as the hooks tell it when it happens.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum State {
    /// It has yet to take its prompt.
    #[default]
    Starting,
    Working,
    /// Its turn is over, and it has answered.
    Idle,
    /// Its turn is over with no answer.
    Error,
    /// The same, for a usage limit.
    Limited,
    /// It was ended before its turn was over.
    Interrupted,
    /// Its agent ended with an earlier daemon of this session, which took along what it knew of it.
    Ended,
}

/// A tool call.
#[derive(Clone, Debug, Serialize)]
pub(crate) struct Step {
    #[serde(skip)]
    id: String,
    #[serde(flatten)]
    does: Does,
    #[serde(skip_serializing_if = "String::is_empty")]
    subject: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    files: Vec<String>,
    tool: String,
    /// `running`, `done` or `failed`; `unfinished` if the turn ended first.
    state: &'static str,
    input: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    result: String,
    /// What else it was given, or what else came of it, where the one or the other is only text.
    #[serde(skip_serializing_if = "Option::is_none")]
    more: Option<String>,
    /// The helper under the thread that took it, if one did.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) helper: Option<String>,
}

impl std::fmt::Display for Step {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let who = (self.helper.as_ref()).map_or(String::new(), |helper| format!(" by {helper}"));
        let more = self.more.as_deref().unwrap_or_default();
        let text = format!(
            "{} {} [{}{who}] {} {more}",
            self.tool, self.input, self.state, self.result
        );
        // On one line, and with nothing that a terminal would act on.
        let line = text.split_whitespace().collect::<Vec<_>>().join(" ");
        f.write_str(&questions::plain(&line))
    }
}

impl State {
    pub(crate) fn word(self) -> &'static str {
        match self {
            State::Starting => "starting",
            State::Working => "working",
            State::Idle => "idle",
            State::Error => "error",
            State::Limited => "limited",
            State::Interrupted => "interrupted",
            State::Ended => "ended",
        }
    }
}

#[derive(Debug)]
pub(crate) struct Thread {
    pub(crate) agent: &'static dyn Agent,
    /// The agent's id for it; empty until its first hook.
    pub(crate) id: String,
    pub(crate) folder: PathBuf,
    /// What was chosen for it, which counts from its next turn on.
    pub(crate) options: Options,
    /// What was chosen for its agent as that was started last.
    pub(crate) given: Options,
    /// The model and the effort that it runs with, or ran with last, as its agent says.
    pub(crate) runs: Options,
    /// Where its agent runs, while it does.
    pub(crate) terminal: Option<Terminal>,
    pub(crate) state: State,
    /// A message was typed that it has not taken yet.
    pub(crate) typed: bool,
    /// The words of each message that was typed and not seen to be taken, and whether just one had them.
    sent: BTreeMap<String, bool>,
    /// Those of the last one, and the number of its entry in the record once that is sure to be its own.
    last: String,
    pub(crate) taken: Option<usize>,
    /// What was pasted in the row for messages may not have been entered, and still stand there.
    pub(crate) draft: bool,
    /// The row of its window for messages, as it is when none stands there.
    pub(crate) empty: String,
    /// The caller has been given how its turn ended.
    pub(crate) told: bool,
    /// Since when its window has said other than its hooks, which have told nothing since.
    doubted: Option<Instant>,
    /// The answer, once its turn is over.
    pub(crate) reply: String,
    /// Why there is none.
    pub(crate) error: String,
    /// When the usage limit that ended its turn is over, if that is known.
    pub(crate) resets: Option<Timestamp>,
    /// The messages that came into the turn at work, or its last, which it may not have got to.
    late: VecDeque<String>,
    /// How many more came before those.
    earlier: usize,
    /// How often the limit was to be over already.
    early: usize,
    pub(crate) steps: VecDeque<Step>,
    /// What it and its helpers ask by a hook.
    pub(crate) questions: Questions,
    /// What its window showed when it was last looked at, if it asks something there.
    pub(crate) window: Option<String>,
    /// When a hook or its window last told of it.
    pub(crate) seen_at: Instant,
    /// Why that could not be looked at last, if it could not.
    pub(crate) unseen: Option<String>,
    /// When that was tried last.
    pub(crate) tried: Instant,
    /// That terminal's number, which the hooks of its agent give.
    pub(crate) number: usize,
    /// All that it and the helpers under it did.
    pub(crate) record: Record,
    pub(crate) helpers: Helpers,
    /// The last of them to end its turn, and when, until its report can wake this thread no more.
    pub(crate) reports: Option<(String, Instant)>,
    /// What else its turns left at work. It holds nobody up, as a server never ends.
    pub(crate) left: Vec<Left>,
    /// When its turn began, and how long that took.
    began: Instant,
    took: Option<Duration>,
}

impl Thread {
    pub(crate) fn new(
        agent: &'static dyn Agent,
        folder: PathBuf,
        options: Options,
        questions: Questions,
        record: Record,
    ) -> Thread {
        Thread {
            agent,
            id: String::new(),
            folder,
            given: options.clone(),
            options,
            runs: Options::new(),
            questions,
            window: None,
            terminal: None,
            seen_at: Instant::now(),
            unseen: None,
            tried: Instant::now(),
            number: 0,
            state: State::Starting,
            typed: false,
            sent: BTreeMap::new(),
            last: String::new(),
            taken: None,
            draft: false,
            empty: String::new(),
            told: false,
            doubted: None,
            reply: String::new(),
            error: String::new(),
            resets: None,
            late: VecDeque::new(),
            earlier: 0,
            early: 0,
            steps: VecDeque::new(),
            record,
            helpers: Helpers::default(),
            reports: None,
            left: Vec::new(),
            began: Instant::now(),
            took: None,
        }
    }

    /// Makes it one of that id that an earlier daemon had.
    pub(crate) fn kept(mut self, id: String) -> Thread {
        self.id = id;
        self.state = State::Ended;
        self.told = true;
        self
    }

    /// The message `text` is about to be typed.
    pub(crate) fn sends(&mut self, text: &str) {
        self.typed = true;
        self.taken = None;
        self.last = words(text);
        let others = self.sent.entry(self.last.clone());
        others.and_modify(|alone| *alone = false).or_insert(true);
    }

    /// The last one was not, for sure.
    pub(crate) fn unsent(&mut self) {
        if self.sent.get(&self.last) == Some(&true) {
            self.sent.remove(&self.last);
        }
    }

    /// It has taken a message of these `words`, which is the last entry. Of several with the same, nothing tells which.
    fn took_in(&mut self, words: &str) {
        if self.sent.get(words) == Some(&true) {
            self.sent.remove(words);
            if words == self.last {
                self.taken = Some(self.record.last());
            }
        }
    }

    /// Whether its turn goes on, or a message waits for its next.
    pub(crate) fn open(&self) -> bool {
        self.typed || matches!(self.state, State::Starting | State::Working)
    }

    /// The helpers under it that work.
    pub(crate) fn working(&self) -> impl Iterator<Item = &Helper> {
        self.helpers.list.iter().filter(|helper| helper.works())
    }

    /// Whether its turn is over, and that of every helper, and no report of one may start another.
    pub(crate) fn settled(&self) -> bool {
        !self.open() && self.working().next().is_none() && self.reports.is_none()
    }

    /// When a wait has it go on, in Unix seconds, if a usage limit ended its turn and it is known how long that lasts.
    pub(crate) fn resets(&self) -> Option<i64> {
        let resets = self.resets.filter(|_| self.state == State::Limited)?;
        Some(resets.as_second())
    }

    /// Whether a usage limit ended its turn that is over `now`, and it rests.
    pub(crate) fn due(&self, now: Timestamp) -> bool {
        let over = self.resets.is_some_and(|resets| resets <= now);
        self.state == State::Limited && over && self.settled()
    }

    /// Whether a wait for it has nothing to wait for: what there is to tell was told, and nothing but a message has it go on.
    pub(crate) fn done(&self) -> bool {
        self.settled() && self.told && self.resets().is_none()
    }

    /// Whether it ends a wait. A usage limit ends one, and the next waits until that is over.
    pub(crate) fn tells(&self) -> bool {
        !self.questions.open.is_empty()
            || self.window.is_some()
            || self.settled() && !(self.told && self.resets().is_some())
    }

    /// Its state in a word.
    pub(crate) fn word(&self) -> &'static str {
        match self.state {
            _ if self.window.is_some() || !self.questions.open.is_empty() => "asks",
            State::Starting | State::Working => self.state.word(),
            _ if self.typed => "working",
            _ if !self.settled() => "helpers_working",
            state => state.word(),
        }
    }

    /// How long its last turn took, or has taken so far.
    pub(crate) fn elapsed(&self) -> Duration {
        self.took.unwrap_or_else(|| self.began.elapsed())
    }

    /// Whether its window says other than its hooks, and it is not yet sure which holds.
    pub(crate) fn doubts(&self) -> bool {
        self.doubted.is_some() && self.window.is_none()
    }

    /// Takes what its window shows `now`, for what no hook tells: that its turn has ended with no answer, that a helper's
    /// report started none, or that it asks its user something there.
    pub(crate) fn seen(&mut self, screen: &Screen, now: Instant) {
        self.seen_at = now;
        let shown = self.agent.screen(screen, self.draft);
        // What a hook tells of may stand in its window too.
        let asks = shown.asks() && self.questions.open.is_empty();
        let ready = matches!(shown, Shown::Ready);
        if let Some(effort) = self.agent.effort(screen) {
            self.runs.insert("effort", effort);
        }
        // While the window says that it works, it may have been woken: no hook tells of that before its first step.
        let limited = self.state == State::Limited && !self.typed;
        // What it offers at a usage limit stands there until it is started again, and no report wakes it from that.
        if (ready || limited && asks)
            && matches!(&self.reports, Some((_, since)) if now.duration_since(*since) >= REPORT)
        {
            self.reports = None;
        }
        self.window = None;
        let asks = asks && !limited;
        if !(asks || ready && self.open()) {
            self.doubted = None;
            return;
        }
        // The hooks may be a moment behind the window.
        if now.duration_since(*self.doubted.get_or_insert(now)) < WATCH {
            return;
        }
        if asks {
            self.window = Some(screen.end().to_owned());
        } else {
            // As when it was interrupted, or could not reach its model.
            self.doubted = None;
            // Not the window itself: all that the thread works with may stand there, and this is kept and told.
            let title = self.agent.about().title;
            let unsaid = || Failed {
                why: format!(
                    "{title} ended its turn without an answer or a word of why: its window may show more"
                ),
                limit: None,
            };
            let failed = self.agent.error(screen).unwrap_or_else(unsaid);
            self.fail(failed, now);
            self.strays();
        }
    }

    /// Takes what `hook` in its window says `now`.
    pub(crate) fn hear(&mut self, heard: Heard, hook: UnixStream, now: Instant) {
        self.seen_at = now;
        self.doubted = None;
        self.window = None;
        let Heard {
            session,
            helper,
            kind,
            silent,
            turn,
            model,
            effort,
            event,
        } = heard;
        // One that the agent's window started as a thread has a session of its own.
        let beside = Some(session).filter(|session| *session != self.id);
        let is_beside = helper.is_none() && beside.is_some();
        let who = helper.or(beside);
        let who = who.as_deref();
        // One that never began is the agent's own, as for what it suggests to its user.
        if matches!(event, Event::Over { .. })
            && who.is_some_and(|id| self.helpers.get(id).is_none())
        {
            return;
        }
        if who.is_none() {
            self.runs.extend(model.map(|model| ("model", model)));
            self.runs.extend(effort.map(|effort| ("effort", effort)));
        }
        let by = who.unwrap_or(&self.id).to_owned();
        let mut began = json!({"kind": "turn", "state": "working"});
        match &event {
            Event::Woken { why, .. } => began["woken"] = json!(whole(why)),
            // Nobody sent that.
            Event::Prompt(prompt) if words(prompt) == GO_ON => {
                began["woken"] = json!("Its usage limit is over");
            }
            _ => {}
        }
        let prompted = if let Event::Prompt(prompt) | Event::Woken { prompt, .. } = &event {
            began["prompt"] = json!(whole(prompt));
            true
        } else {
            false
        };
        // A helper's start is told once, but its end after each task.
        if let Some(id) = who {
            if !matches!(event, Event::Stepped(_)) {
                let starts = matches!(event, Event::Starts);
                let mut helper = Helper::new(id, kind, turn, is_beside);
                helper.silent = silent;
                let began_so = self.helpers.at_work(helper, starts);
                self.introduce();
                if began_so || prompted {
                    self.note(who, began);
                }
            }
        } else if prompted {
            let typed = matches!(event, Event::Prompt(_));
            self.typed &= !typed;
            // A person's words may have come with the report.
            if let Event::Prompt(prompt) | Event::Woken { prompt, .. } = &event {
                self.reports
                    .take_if(|(helper, _)| prompt.contains(&*helper));
                self.left.retain(|left| !prompt.contains(&left.id));
            }
            if self.state != State::Working {
                self.work();
                self.reply.clear();
                self.steps.clear();
                self.late.clear();
                self.earlier = 0;
                self.began = now;
            } else if let Event::Prompt(prompt) = &event {
                self.late.push_back(whole(prompt));
                if self.late.len() > LATE {
                    self.late.pop_front();
                    self.earlier += 1;
                }
            }
            self.note(None, began);
            if let Event::Prompt(prompt) = &event {
                self.took_in(&words(prompt));
            }
        } else if matches!(
            event,
            Event::Step(_) | Event::Asks(_) | Event::Over { .. } | Event::Failed(_)
        ) && self.state != State::Working
        {
            // It works again of its own, as after a helper's report.
            self.work();
            self.note(None, began);
        }
        let ends = matches!(
            event,
            Event::Over { .. } | Event::Failed(_) | Event::Interrupted
        );
        self.takes(event, who, &by, hook, now);
        if ends {
            self.strays();
        }
        self.introduce();
    }

    /// Takes what it tells of a turn, `who`'s if a helper's: `by` names it or the thread.
    fn takes(&mut self, event: Event, who: Option<&str>, by: &str, hook: UnixStream, now: Instant) {
        match event {
            Event::Prompt(_) | Event::Woken { .. } | Event::Starts => {}
            Event::Step(call) => self.step(who, by, call),
            Event::Stepped(done) => self.stepped(who, by, done),
            Event::Asks(mut questions) => {
                for one in &mut questions {
                    (one.text, one.cut) = cap(&one.text, WHOLE);
                    for choice in &mut one.choices {
                        // On one line, as an answer has to be.
                        choice.label = whole(&choice.label.replace(char::is_control, " "));
                        choice.about = whole(&choice.about);
                    }
                }
                let open = self.questions.add(self.number, who, questions, hook, now);
                let mut entry = open.facts();
                entry["kind"] = json!("question");
                entry["state"] = json!("open");
                self.record.add(entry);
            }
            Event::Over {
                reply,
                reports,
                left,
            } => {
                self.helpers.over(by);
                if let Some(id) = who {
                    self.rest(id, State::Idle, &reply);
                    if reports {
                        self.reports = Some((id.to_owned(), now));
                    }
                } else {
                    self.reply = reply;
                    if let Some(left) = left {
                        self.leaves(left);
                    }
                    self.over(State::Idle, now);
                }
            }
            Event::Failed(failed) => {
                self.helpers.over(by);
                if let Some(id) = who {
                    self.rest(id, State::Error, "");
                } else {
                    self.fail(failed, now);
                }
            }
            Event::Interrupted => {
                self.helpers.over(by);
                if who.is_none() && self.state == State::Working {
                    self.over(State::Interrupted, now);
                }
            }
        }
    }

    /// Answers the question `id`, or says why that cannot be.
    pub(crate) fn answer(&mut self, id: &str, answer: &Answer) -> Result<(), String> {
        let open = self.questions.answer(id, answer)?;
        self.closed(&open, answer);
        Ok(())
    }

    /// Closes the questions whose time is up `now`, or that are not asked any more: whether there were any.
    pub(crate) fn lapse(&mut self, now: Instant) -> bool {
        let lapsed = self.questions.lapse(now);
        for (open, why) in &lapsed {
            self.closed(open, &Err(why.clone()));
        }
        !lapsed.is_empty()
    }

    /// Closes the questions that `which` picks. Their hooks wait on until they are dropped.
    pub(crate) fn withdraw(&mut self, which: impl Fn(&Open) -> bool, why: &str) -> Vec<Open> {
        let closed = self.questions.close(which, why);
        for open in &closed {
            self.closed(open, &Err(why.to_owned()));
        }
        closed
    }

    fn closed(&mut self, open: &Open, answer: &Answer) {
        let mut entry = json!({"kind": "question", "question": open.id});
        match answer {
            Ok(answers) => {
                entry["state"] = json!("answered");
                entry["answers"] = json!(answers);
            }
            Err(why) => {
                entry["state"] = json!("unanswered");
                entry["why"] = json!(why);
            }
        }
        self.note(open.helper.as_deref(), entry);
    }

    /// Takes that a step begins, `who`'s if a helper's: `by` names it or the thread.
    fn step(&mut self, who: Option<&str>, by: &str, call: Call) {
        if let Some(start) = call.starts {
            self.helpers.called(who, by, &call.id, start);
        }
        let input = action(&call.input);
        let stops = Does::Helper {
            with_helper: Some(WithHelper::Stop),
        };
        // Claude Code stops a command or a monitor by the same tool.
        let is_left = self.left.iter().any(|left| left.id == call.subject);
        let does = if call.does == stops && is_left {
            Does::Other
        } else {
            call.does
        };
        let step = Step {
            id: call.id,
            does,
            subject: clip(&call.subject, CUT).to_owned(),
            files: call.files.into_iter().take(FILES).collect(),
            tool: call.tool,
            state: "running",
            input: clip(&input, CUT).to_owned(),
            result: String::new(),
            more: call.more.as_deref().map(|more| clip(more, CUT).to_owned()),
            helper: who.map(str::to_owned),
        };
        let mut entry = json!(step);
        entry["kind"] = json!("step");
        entry["step"] = json!(step.id);
        entry["input"] = json!(whole(&input));
        if let Some(more) = call.more {
            entry["more"] = json!(whole(&more));
        }
        self.record.add(entry);
        if self.steps.len() == STEPS {
            self.steps.pop_front();
        }
        self.steps.push_back(step);
    }

    /// Takes that a step is done.
    fn stepped(&mut self, who: Option<&str>, by: &str, done: Done) {
        let state = if done.failed { "failed" } else { "done" };
        let result = plain(&done.result);
        let began = self.steps.iter().find(|step| step.id == done.id);
        let mut entry = json!(began.map_or(done.does, |step| step.does));
        entry["kind"] = json!("step");
        entry["step"] = json!(done.id);
        entry["tool"] = json!(done.tool);
        entry["state"] = json!(state);
        entry["result"] = json!(whole(&result));
        if let Some(more) = &done.more {
            entry["more"] = json!(whole(more));
        }
        self.note(who, entry);
        if let Some(step) = self.steps.iter_mut().find(|s| s.id == done.id) {
            step.state = state;
            step.result = end(&result);
            if let Some(more) = &done.more {
                step.more = Some(clip(more, CUT).to_owned());
            }
        }
        // If the turn ends well, its end tells what there is.
        if let Some(left) = done.left {
            self.left.push(short(left));
        }
        if let Some(Did::Interrupted(id)) = &done.did {
            self.left.retain(|left| left.id != *id);
        }
        let agent = self.agent;
        let over = match &done.did {
            Some(Did::Started(start)) => start.helper.clone().zip(start.over.clone()),
            _ => None,
        };
        if let Some(id) = done
            .did
            .and_then(|did| self.helpers.answered(agent, who, by, &done.id, did))
        {
            self.rest(&id, State::Interrupted, "");
        }
        if let Some((id, reply)) = over
            && self.working().any(|helper| helper.id == id)
        {
            self.rest(&id, State::Idle, &reply);
        }
    }

    /// Its turn `left` all this at work. The helpers that it started and that are not among them have ended, which no hook
    /// told.
    fn leaves(&mut self, left: Vec<Left>) {
        let at_work = |id: &str| left.iter().any(|left| left.id == id);
        let gone = |helper: &&Helper| helper.under(&self.id) && !at_work(&helper.id);
        let gone: Vec<_> = (self.working().filter(gone))
            .map(|helper| helper.id.clone())
            .collect();
        for id in gone {
            self.rest(&id, State::Interrupted, "");
        }
        let helper = |id: &str| self.helpers.list.iter().any(|helper| helper.id == id);
        let left = left.into_iter().filter(|left| !helper(&left.id));
        self.left = left.map(short).collect();
    }

    /// Once the thread rests, and all helpers whose end is told, so do the others: their calls ended with the turns.
    fn strays(&mut self) {
        if self.state == State::Working || self.working().any(|helper| !helper.silent) {
            return;
        }
        let strays: Vec<_> = self.working().map(|helper| helper.id.clone()).collect();
        for id in strays {
            self.rest(&id, State::Interrupted, "");
        }
    }

    /// Adds an entry to the record: the helper `who`'s, or its own.
    fn note(&mut self, who: Option<&str>, mut entry: Value) {
        if let Some(helper) = who {
            entry["helper"] = json!(helper);
        }
        self.record.add(entry);
    }

    /// Adds what was learned of the helpers.
    fn introduce(&mut self) {
        for id in std::mem::take(&mut self.helpers.learned) {
            let Some(helper) = self.helpers.get(&id) else {
                continue;
            };
            let mut entry = helper.facts();
            entry["kind"] = json!("helper");
            if let Some(task) = &helper.task {
                entry["task"] = json!(whole(task));
            }
            if let Some(entry) = entry.as_object_mut() {
                entry.remove("state");
            }
            self.record.add(entry);
        }
    }

    /// The turn of the helper `id` has ended so, with that answer if it has one.
    fn rest(&mut self, id: &str, state: State, reply: &str) {
        let Some(helper) = self.helpers.get(id) else {
            return;
        };
        helper.state = state;
        self.withdraw(|open| open.helper.as_deref() == Some(id), ITS_TURN_ENDED);
        let mut entry = json!({"kind": "turn", "state": state.word()});
        if state == State::Idle {
            entry["reply"] = json!(whole(reply));
        }
        self.note(Some(id), entry);
        if state != State::Idle {
            self.unfinished(|step| step.helper.as_deref() == Some(id));
        }
    }

    fn work(&mut self) {
        self.state = State::Working;
        self.told = false;
        self.error.clear();
        self.took = None;
    }

    /// Its turn has ended with no answer.
    fn fail(&mut self, Failed { why, limit }: Failed, now: Instant) {
        let Some(when) = limit else {
            return self.unanswered(why, State::Error, now);
        };
        let wall = ZonedDateTime::now();
        self.resets = reset::time(&when, &wall);
        if self.resets.is_some_and(|over| over > wall.timestamp()) {
            self.early = 0;
        } else if self.resets.is_some() {
            self.early += 1;
            self.resets = (self.early <= TRIES).then(|| wall.timestamp() + AGAIN);
        }
        self.unanswered(why, State::Limited, now);
    }

    /// Its agent is about to be ended, to be started again: what ends with that, and what may be lost, in words.
    pub(crate) fn restarts(&mut self) -> String {
        let mut left = self.left.clone();
        left.extend(self.working().map(|helper| Left {
            id: helper.id.clone(),
            kind: "helper".to_owned(),
            what: helper.task.clone().unwrap_or_default(),
        }));
        // No hook tells whether its model was given one. After a turn with an answer it was, or is with the next.
        let cut = matches!(self.state, State::Limited | State::Interrupted);
        let late = if cut {
            self.late.clone()
        } else {
            VecDeque::new()
        };
        if left.is_empty() && late.is_empty() {
            return String::new();
        }
        let mut words = "\nIts agent was ended for that".to_owned();
        if !left.is_empty() {
            let _ = write!(
                words,
                ", and with it what it had left running: {}",
                names(&left)
            );
        }
        if !late.is_empty() {
            words += "\nIt may not have these messages, which came into the turn that its usage limit ended:";
            for message in &late {
                let _ = write!(words, "\n- {}", clip(message, CUT));
            }
            if self.earlier > 0 {
                let _ = write!(words, "\nand {} earlier ones", self.earlier);
            }
        }
        let earlier = if late.is_empty() { 0 } else { self.earlier };
        self.record
            .add(json!({"kind": "restart", "left": left, "late": late, "earlier": earlier}));
        words
    }

    /// It is at its usage limit still, as it could not be started again, which was told.
    pub(crate) fn limited(&mut self, why: String) {
        self.state = State::Limited;
        self.error = why;
        self.told = true;
    }

    /// Its turn has ended so, and that leaves it in that `state`.
    pub(crate) fn unanswered(&mut self, why: String, state: State, now: Instant) {
        self.typed = false;
        self.reply.clear();
        self.error = why;
        self.over(state, now);
    }

    /// It has come to rest so, and with it its turn, if that was not over.
    fn over(&mut self, state: State, now: Instant) {
        self.withdraw(|open| open.helper.is_none(), ITS_TURN_ENDED);
        let mut entry = json!({"kind": "turn", "state": state.word()});
        match state {
            State::Idle => entry["reply"] = json!(whole(&self.reply)),
            State::Error | State::Limited => entry["error"] = json!(whole(&self.error)),
            _ => {}
        }
        if !matches!(state, State::Error | State::Limited) {
            self.error.clear();
        }
        let was = std::mem::replace(&mut self.state, state);
        if state == State::Interrupted && was != State::Limited {
            self.late.clear();
            self.earlier = 0;
        }
        if let Some(resets) = self.resets() {
            entry["resets_at"] = json!(resets);
        }
        if was == State::Working || was == State::Limited && state == State::Error {
            self.note(None, entry);
        }
        if state == State::Idle {
            self.early = 0;
        }
        self.told = false;
        self.took.get_or_insert(now.duration_since(self.began));
        // A helper's may go on.
        self.unfinished(|step| step.helper.is_none());
    }

    fn unfinished(&mut self, whose: impl Fn(&Step) -> bool) {
        let running = self.steps.iter_mut().filter(|s| s.state == "running");
        for step in running.filter(|step| whose(step)) {
            step.state = "unfinished";
        }
    }

    /// Its agent has ended `now`, and all that ran under it, `why` if not by a halt: whether that cut something short.
    pub(crate) fn ended(&mut self, why: Option<String>, now: Instant) -> bool {
        // One that waits for a usage limit to be over does so no more.
        let cut = !self.settled() || self.state == State::Limited;
        let open = self.open();
        self.seen_at = now;
        self.terminal = None;
        self.unseen = None;
        self.window = None;
        self.typed = false;
        self.sent.clear();
        self.left.clear();
        self.draft = false;
        self.doubted = None;
        self.reports = None;
        let working: Vec<_> = self.working().map(|helper| helper.id.clone()).collect();
        for id in working {
            self.rest(&id, State::Interrupted, "");
        }
        self.helpers.end();
        match why {
            _ if !cut => {}
            None => self.over(State::Interrupted, now),
            Some(why) if open => self.unanswered(why, State::Error, now),
            Some(why) => {
                self.error = why;
                self.over(State::Error, now);
            }
        }
        cut
    }
}

/// What a tool is given: a command or a patch as it is, anything else as JSON.
fn action(input: &Value) -> String {
    let command = Some(&input["command"]).filter(|command| command.is_string());
    plain(command.unwrap_or(input))
}

/// The words of `text`, by which a message is known: an agent may change the space between them.
fn words(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// What a turn `left` running, in a line.
pub(crate) fn names(left: &[Left]) -> String {
    let names = left.iter().map(|left| format!("{} {}", left.kind, left.id));
    let mut names = names.take(LEFT).collect::<Vec<_>>().join(", ");
    if left.len() > LEFT {
        let _ = write!(names, " and {} more", left.len() - LEFT);
    }
    names
}

/// `text` as the record holds it.
fn whole(text: &str) -> String {
    cap(text, WHOLE).0
}

fn short(left: Left) -> Left {
    Left {
        what: clip(&left.what, CUT).to_owned(),
        ..left
    }
}

fn plain(value: &Value) -> String {
    value
        .as_str()
        .map_or_else(|| value.to_string(), str::to_owned)
}

/// The end of `text`, which says more of how a command went than its start.
fn end(text: &str) -> String {
    let from = text.ceil_char_boundary(text.len().saturating_sub(CUT));
    let cut = if from > 0 { "… " } else { "" };
    format!("{cut}{}", &text[from..])
}

#[cfg(test)]
mod tests;
