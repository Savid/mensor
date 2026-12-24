//! A bounded emergency stop. Only the root belongs to the ledger. The transcript
//! suggests child IDs and the API must confirm each direct parent before use.

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use harness_kit::{Known, Reason, Reply, Trace};
use serde::Serialize;
use serde_json::{Value, json};

use crate::{Amp, Api, Failure, messages, time};

/// Limits include the root. One slow branch must leave time for the others.
const THREADS: usize = 32;
const PARALLEL: usize = 4;
const VISIT: Duration = Duration::from_secs(8);

const QUIET: Duration = Duration::from_secs(10);
const POLL: Duration = Duration::from_secs(2);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Pass {
    Discover,
    Verify,
    Watch { recursive: bool },
}

// A turn can start and end between probes. A changed transcript or state timestamp
// restarts the quiet interval even if both samples say idle.
#[derive(Default, PartialEq, Eq)]
struct Activity {
    reported: Option<u64>,
    state: String,
    messages: usize,
    latest: Option<u64>,
    last: Option<u64>,
    history: u64,
    prompts: usize,
}

impl Activity {
    fn observe(&mut self, msg: &Value) {
        self.messages += 1;
        let revision = messages::revision(msg);
        self.last = Some(revision);
        self.history = messages::revision(&(self.history, revision));
        self.latest = self.latest.max(messages::created_at(msg));
        if msg["role"] == "user" && !messages::text(msg).is_empty() {
            self.prompts += 1;
        }
    }

    // Do not repeat a POST just because Amp still shows an old working state.
    fn resumed_since(&self, old: &Self) -> bool {
        if matches!(self.state.as_str(), "idle" | "error") {
            return false;
        }
        let fresh_work =
            self.state == "working" && old.state == "working" && self.reported > old.reported;
        matches!(old.state.as_str(), "idle" | "error")
            || (old.messages > 0 && self.prompts > old.prompts)
            || fresh_work
    }
}

fn valid(id: &str) -> bool {
    (3..=80).contains(&id.len())
        && id.starts_with("T-")
        && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

#[derive(Default)]
struct Children {
    calls: BTreeSet<String>,
    ids: BTreeSet<String>,
    incomplete: bool,
    limited: bool,
    activity: Activity,
}

impl Children {
    // A link, an instruction, a Task ID, or another tool's output never names a target.
    fn message(&mut self, msg: &Value, pass: Pass) {
        self.activity.observe(msg);
        if matches!(pass, Pass::Watch { recursive: false }) {
            return;
        }
        let Some(blocks) = msg["content"].as_array() else {
            return;
        };
        for block in blocks {
            match (msg["role"].as_str(), block["type"].as_str()) {
                (Some("assistant"), Some("tool_use")) if block["name"] == "create_thread" => {
                    if self.calls.len() == THREADS {
                        self.limited = true;
                    } else if let Some(id) = block["id"]
                        .as_str()
                        .filter(|s| !s.is_empty() && s.len() <= 128)
                    {
                        self.calls.insert(id.to_owned());
                    } else {
                        self.incomplete = true;
                    }
                }
                (Some("user"), Some("tool_result"))
                    if block["toolUseID"]
                        .as_str()
                        .is_some_and(|id| self.calls.remove(id)) =>
                {
                    let run = &block["run"];
                    let result = &run["result"];
                    if run["status"] != "done" || !result["executor"].is_string() {
                        self.incomplete = true;
                    } else if result["executor"] == "orb" {
                        match result["threadID"].as_str().filter(|s| valid(s)) {
                            Some(id) if self.ids.len() < THREADS => {
                                self.ids.insert(id.to_owned());
                            }
                            Some(_) => self.limited = true,
                            None => self.incomplete = true,
                        }
                    }
                }
                _ => {}
            }
        }
    }

    fn scan(&mut self, api: &Api, thread: &str, until: Instant, pass: Pass) -> Result<(), Failure> {
        let mut cursor = None;
        for _ in 0..messages::PAGES {
            let page = api.messages(thread, cursor.as_deref(), until)?;
            for message in page.items {
                self.message(&message, pass);
            }
            cursor = page.next;
            if cursor.is_none() {
                self.incomplete |= !self.calls.is_empty();
                return Ok(());
            }
        }
        self.limited = true;
        Err(Failure::HistoryLimit)
    }
}

#[derive(Serialize)]
struct Node {
    thread: String,
    parent: Option<String>,
    #[serde(skip)]
    candidates: BTreeSet<String>,
    #[serde(skip)]
    latest: Option<u64>,
    #[serde(skip)]
    previous: Option<Activity>,
    #[serde(skip)]
    changed: bool,
    /// No automatic retry of an ambiguous POST.
    interrupt: Option<String>,
    attempts: u32,
    state: Known<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    issue: Option<String>,
}

impl Node {
    fn new(thread: String, parent: Option<String>) -> Self {
        Self {
            thread,
            candidates: parent.iter().cloned().collect(),
            parent,
            latest: None,
            previous: None,
            changed: false,
            interrupt: None,
            attempts: 0,
            state: Known::Unknown,
            issue: Some("not visited".into()),
        }
    }

    fn interrupt(&mut self, api: &Api, until: Instant) {
        if self.interrupt.is_none()
            && until.saturating_duration_since(Instant::now()) >= harness_kit::curl::MIN_REQUEST
        {
            self.attempts += 1;
            self.interrupt = Some(match api.interrupt(&self.thread, until) {
                Ok(()) => "accepted".to_owned(),
                Err(e) => problem(&e),
            });
        }
    }

    fn monitor(&mut self, sample: Activity, api: &Api, until: Instant, prior_attempt: bool) {
        self.changed = self.previous.as_ref() != Some(&sample);
        if prior_attempt
            && self.interrupt.as_deref() == Some("accepted")
            && self
                .previous
                .as_ref()
                .is_some_and(|old| sample.resumed_since(old))
        {
            self.interrupt = None;
            self.interrupt(api, until);
        }
        self.previous = Some(sample);
    }

    fn visit(&mut self, api: &Api, began: u64, deadline: Instant, pass: Pass) -> Children {
        let mut children = Children::default();
        let until = deadline.min(Instant::now() + VISIT);
        self.state = Known::Unknown;
        // In watch mode sample the initial state before stopping the root. If
        // a queue starts immediately the two working reports can differ only
        // by timestamp. Never wait for the transcript to send the first POST.
        let initial = self.parent.is_none() && self.attempts == 0;
        let probe = if initial {
            until.min(Instant::now() + Duration::from_secs(1))
        } else {
            until
        };
        let metadata = api.metadata(&self.thread, probe);
        if initial {
            self.interrupt(api, until);
        }
        let meta = match metadata {
            Ok(m) => m,
            Err(e) => {
                self.issue = Some(problem(&e));
                return children;
            }
        };
        if self.parent.is_some() {
            if !meta
                .parent
                .as_ref()
                .is_some_and(|id| self.candidates.contains(id))
            {
                self.issue = Some("parent not verified".to_owned());
                return children;
            }
            self.parent = meta.parent;
        }
        let state = meta.state.unwrap_or_else(|| "starting".to_owned());
        let terminal = matches!(state.as_str(), "idle" | "error");
        let prior_attempt = self.attempts > 0 && !initial;
        if pass != Pass::Verify {
            if !terminal {
                self.interrupt(api, until);
            }
            let scan = children.scan(api, &self.thread, until, pass);
            let complete = scan.is_ok();
            self.issue = match scan {
                Err(e) => Some(problem(&e)),
                Ok(()) if children.limited => Some("child limit reached".into()),
                Ok(()) if children.incomplete => Some("incomplete child discovery".into()),
                Ok(()) => None,
            };
            self.latest = self.latest.max(children.activity.latest);
            if matches!(pass, Pass::Watch { .. }) && !complete && self.previous.is_none() {
                // Even without history, a later working timestamp can identify a restart.
                self.previous = Some(Activity {
                    state: state.clone(),
                    reported: meta.state_at,
                    ..Activity::default()
                });
            }
            if complete && matches!(pass, Pass::Watch { .. }) {
                let mut sample = std::mem::take(&mut children.activity);
                sample.reported = meta.state_at;
                // A first POST on an idle root may have done nothing. A prompt
                // appearing in the subsequent scan must not hide the next start.
                sample.state = if initial && terminal {
                    state.clone()
                } else {
                    observed(&state, meta.state_at, self.latest)
                };
                self.monitor(
                    sample,
                    api,
                    deadline.min(Instant::now() + VISIT),
                    prior_attempt,
                );
            }
        }
        let value = observed(&state, meta.state_at, self.latest);
        if value == "pending" && pass != Pass::Verify {
            self.interrupt(api, deadline.min(Instant::now() + VISIT));
        }
        self.state = Known::Seen {
            value,
            at: time::now().saturating_sub(began),
        };
        children
    }

    fn confirmed(&self) -> bool {
        self.issue.is_none()
            && self.interrupt.as_deref().is_none_or(|i| i == "accepted")
            && self.state.value().is_some_and(|s| {
                matches!(s.as_str(), "idle" | "error" | "interrupted" | "incomplete")
            })
    }
}

fn observed(state: &str, reported: Option<u64>, latest: Option<u64>) -> String {
    if matches!(state, "idle" | "error") && (reported.is_none() || reported < latest) {
        "pending".into()
    } else {
        state.to_owned()
    }
}

// Keep reports bounded, without copying an API error body into the result.
fn problem(e: &Failure) -> String {
    match e {
        Failure::Status(status, _) => format!("HTTP {status}"),
        Failure::Late => "deadline reached".to_owned(),
        Failure::Unreached(_) => "no usable response".to_owned(),
        Failure::NoKey | Failure::TooLong | Failure::HistoryLimit => e.describe(),
    }
}

impl Amp {
    pub(super) fn halt_tree(
        &mut self,
        at: usize,
        until: Instant,
        recursive: bool,
        sustain: bool,
    ) -> Reply {
        let root = &self.ledger.threads[at].thread;
        if !valid(root) {
            return Reply::refused("invalid root thread ID");
        }
        if self.api.key_missing() {
            return Self::failed(&Failure::NoKey);
        }
        let mut trace = Trace::new();
        let mut nodes = vec![Node::new(root.clone(), None)];
        trace.push("root", root);
        let limited = if sustain {
            self.watch(at, &mut nodes, &mut trace, until, recursive)
        } else {
            nodes[0].interrupt(&self.api, until.min(Instant::now() + VISIT));
            let mut limited = false;
            for pass in [Pass::Discover, Pass::Discover, Pass::Verify] {
                limited |= walk(
                    &self.api,
                    self.ledger.began,
                    &mut nodes,
                    &mut trace,
                    until,
                    pass,
                );
            }
            limited | matches!(self.refresh(at, &mut nodes[0], until), Refresh::Limit)
        };
        if let Err(why) = self.save_if_changed() {
            nodes[0].issue = Some(why);
        }
        report(&nodes, trace, limited || Instant::now() >= until, sustain)
    }
}

fn report(nodes: &[Node], trace: Trace, limited: bool, sustain: bool) -> Reply {
    let mut view = String::new();
    for node in nodes {
        let _ = writeln!(
            view,
            "{}: {}{}{}",
            node.thread,
            node.state.value().map_or("unknown", String::as_str),
            node.interrupt.as_ref().map_or(String::new(), |s| format!(
                ", interrupt {s} ({} attempted)",
                node.attempts
            )),
            node.issue
                .as_ref()
                .map_or(String::new(), |s| format!(", {s}"))
        );
    }
    let (reason, detail) = if limited {
        (
            Reason::Bound,
            "stop reached a limit before inactivity could be confirmed",
        )
    } else if nodes.iter().all(Node::confirmed) {
        (
            Reason::Done,
            if sustain {
                "no activity observed for 10 seconds; queued messages may still run later"
            } else {
                "no active turns observed in the discovered tree"
            },
        )
    } else {
        (
            Reason::Changed,
            "some turns or branches could not be confirmed stopped",
        )
    };
    Reply::new(reason, detail)
        .facts(&json!({"threads":nodes}))
        .view(view)
        .trace(trace)
}

enum Refresh {
    Stable,
    Changed,
    Limit,
}

impl Amp {
    // The last ledger refresh is part of the observation. If it sees a new turn,
    // include it in the watch instead of claiming that the root stayed quiet.
    fn refresh(&mut self, at: usize, root: &mut Node, until: Instant) -> Refresh {
        match self.look(at, 0, until) {
            Ok(look) => {
                let entry = &self.ledger.threads[at];
                root.state = Known::Seen {
                    value: entry.state.clone(),
                    at: entry.seen.saturating_sub(self.ledger.began),
                };
                if !look.settled && matches!(entry.state.as_str(), "idle" | "error") {
                    root.issue = Some("latest turn not settled".into());
                }
                if root.previous.as_ref().is_some_and(|sample| {
                    sample.reported != look.reported
                        || (look.last.is_some() && sample.last != look.last)
                }) || !matches!(
                    entry.state.as_str(),
                    "idle" | "error" | "incomplete" | "interrupted"
                ) {
                    Refresh::Changed
                } else {
                    Refresh::Stable
                }
            }
            Err(e) => {
                if matches!(e, Failure::Status(403 | 404 | 410, _)) {
                    self.lose(at);
                } else if !root.confirmed() {
                    let entry = &mut self.ledger.threads[at];
                    entry.settled = false;
                    entry.state = root
                        .state
                        .value()
                        .cloned()
                        .unwrap_or_else(|| "unknown".into());
                    entry.seen = time::now();
                    self.dirty = true;
                }
                root.issue = Some(problem(&e));
                if matches!(e, Failure::HistoryLimit | Failure::Late) {
                    Refresh::Limit
                } else {
                    Refresh::Stable
                }
            }
        }
    }

    // Count only time between complete samples. A long walk alone cannot prove quiet.
    fn watch(
        &mut self,
        at: usize,
        nodes: &mut Vec<Node>,
        trace: &mut Trace,
        until: Instant,
        recursive: bool,
    ) -> bool {
        let mut quiet_since = None;
        // Reserve time within the same deadline to reconcile the ledger on timeout.
        let end = until.checked_sub(Duration::from_secs(3)).unwrap_or(until);
        loop {
            let started = Instant::now();
            let limited = walk(
                &self.api,
                self.ledger.began,
                nodes,
                trace,
                end,
                Pass::Watch { recursive },
            );
            let now = Instant::now();
            let failed = nodes
                .iter()
                .any(|node| node.interrupt.as_deref().is_some_and(|i| i != "accepted"));
            if limited || failed || now >= end {
                let result = self.refresh(at, &mut nodes[0], until);
                return limited || now >= end || matches!(result, Refresh::Limit);
            }
            if nodes.iter().all(Node::confirmed) {
                if nodes.iter().any(|n| n.changed) {
                    quiet_since = Some(now);
                }
                let since = *quiet_since.get_or_insert(now);
                if started.saturating_duration_since(since) >= QUIET {
                    match self.refresh(at, &mut nodes[0], until) {
                        Refresh::Stable => return false,
                        Refresh::Limit => return true,
                        Refresh::Changed => {
                            quiet_since = None;
                            continue;
                        }
                    }
                }
            } else {
                quiet_since = None;
            }
            std::thread::sleep(POLL.min(end.saturating_duration_since(Instant::now())));
        }
    }
}

fn walk(
    api: &Api,
    began: u64,
    nodes: &mut Vec<Node>,
    trace: &mut Trace,
    until: Instant,
    pass: Pass,
) -> bool {
    let mut limited = false;
    let verify = pass == Pass::Verify;
    let mut first = usize::from(verify);
    let mut visited = 0;
    while first < nodes.len() {
        if Instant::now() >= until {
            limited = true;
            break;
        }
        let end = nodes.len();
        let found = visit_level(api, began, &mut nodes[first..end], until, pass);
        visited += found.len();
        limited |= found.len() < end - first;
        for (offset, children) in found {
            limited |= children.limited;
            let parent = nodes[first + offset].thread.clone();
            for id in children.ids {
                if let Some(known) = nodes.iter_mut().find(|n| n.thread == id) {
                    if known.parent.is_some() {
                        known.candidates.insert(parent.clone());
                    } else {
                        nodes[first + offset].issue = Some("cycle to root".into());
                    }
                } else if nodes.len() < THREADS {
                    trace.push("candidate", &id);
                    nodes.push(Node::new(id, Some(parent.clone())));
                } else {
                    limited = true;
                }
            }
        }
        first = end;
    }
    trace.push(
        if verify { "verification" } else { "discovery" },
        &format!("{visited} visits attempted"),
    );
    limited
}

// A slow sibling occupies one slot. Other workers keep taking the next available thread.
fn visit_level(
    api: &Api,
    began: u64,
    nodes: &mut [Node],
    until: Instant,
    pass: Pass,
) -> Vec<(usize, Children)> {
    let workers = PARALLEL.min(nodes.len());
    let queue = Mutex::new(nodes.iter_mut().enumerate());
    std::thread::scope(|scope| {
        let mut jobs = Vec::new();
        for _ in 0..workers {
            let job = std::thread::Builder::new().spawn_scoped(scope, || {
                let mut results = Vec::new();
                while Instant::now() < until {
                    let Some((i, node)) = queue.lock().ok().and_then(|mut q| q.next()) else {
                        break;
                    };
                    results.push((i, node.visit(api, began, until, pass)));
                }
                results
            });
            if let Ok(handle) = job {
                jobs.push(handle);
            }
        }
        let mut found: Vec<_> = jobs
            .into_iter()
            .flat_map(|job| job.join().unwrap_or_default())
            .collect();
        found.sort_by_key(|(index, _)| *index);
        found
    })
}

#[cfg(test)]
mod tests {
    use super::Activity;

    fn sample(state: &str, reported: u64, prompts: usize) -> Activity {
        Activity {
            state: state.into(),
            reported: Some(reported),
            messages: prompts,
            prompts,
            ..Activity::default()
        }
    }

    #[test]
    fn a_manual_prompt_on_stale_idle_and_its_working_report_are_one_restart() {
        let idle = sample("idle", 1, 1);
        let pending = sample("pending", 1, 2);
        let working = sample("working", 2, 2);
        assert!(pending.resumed_since(&idle));
        assert!(!working.resumed_since(&pending));
    }

    #[test]
    fn a_new_working_report_can_reveal_a_turn_that_started_between_samples() {
        let old = sample("working", 1, 1);
        assert!(!old.resumed_since(&old));
        assert!(sample("working", 2, 1).resumed_since(&old));
    }
}
