//! Two bounded passes over the owner's recent threads. An interrupt is never retried, even on a lost reply.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::time::Instant;

use harness_kit::{Reason, Reply};
use serde_json::json;

use crate::LOOKUP_PAGES;
use crate::api::{Api, Failure};

type Parents = BTreeMap<String, Option<String>>;

/// Keep the IDs from successful pages even when a later page fails.
fn running(
    api: &Api,
    parents: &mut Parents,
    candidates: &mut Vec<(String, u64)>,
    until: Instant,
) -> Result<(), Failure> {
    let mut cursor = None;
    for _ in 0..LOOKUP_PAGES {
        let page = api.threads(cursor.as_deref(), until)?;
        for meta in page.items {
            if !matches!(meta.state.as_deref(), Some("idle" | "error")) {
                candidates.push((meta.id.clone(), meta.state_at.unwrap_or(0)));
            }
            parents.insert(meta.id, meta.parent);
        }
        cursor = page.next;
        if cursor.is_none() {
            break;
        }
    }
    Ok(())
}

/// An absent parent in the list may be older than its running child. An unreadable parent proves nothing.
fn descendant(
    api: &Api,
    id: &str,
    root: &str,
    parents: &mut Parents,
    until: Instant,
) -> Result<bool, String> {
    let mut at = id.to_owned();
    let mut path = BTreeSet::new();
    loop {
        if !path.insert(at.clone()) {
            return Err(format!("cycle at {at}"));
        }
        if !parents.contains_key(&at) {
            if Instant::now() >= until {
                return Err(Failure::Late.describe());
            }
            let meta = api
                .metadata(&at, until)
                .map_err(|e| format!("{at}: {}", e.describe()))?;
            parents.insert(at.clone(), meta.parent);
        }
        match parents[&at].as_deref() {
            Some(parent) if parent == root => return Ok(true),
            Some(parent) => at = parent.to_owned(),
            None => return Ok(false),
        }
    }
}

pub(super) fn under(
    api: &Api,
    root: &str,
    report: Result<u64, &Failure>,
    own: Option<Result<(), Failure>>,
    until: Instant,
) -> Reply {
    let mut asked: BTreeMap<_, _> = own.map(|r| (root.to_owned(), r)).into_iter().collect();
    let mut unresolved = BTreeMap::new();
    if let Err(failure) = report {
        unresolved.insert(root.to_owned(), failure.describe());
    }
    let mut parents = Parents::new();
    for pass in 1..=2 {
        let mut candidates = Vec::new();
        if let Err(failure) = running(api, &mut parents, &mut candidates, until) {
            unresolved.insert(format!("list pass {pass}"), failure.describe());
        }
        for (id, when) in candidates {
            if asked.contains_key(&id) {
                continue;
            }
            if id == root {
                // A new turn started after the root was seen settled. Do not interrupt it silently.
                if report.is_ok_and(|before| when > before) {
                    unresolved.insert(id, "a new turn started during the halt".into());
                }
                continue;
            }
            match descendant(api, &id, root, &mut parents, until) {
                Ok(under) => {
                    unresolved.remove(&id);
                    if under {
                        let outcome = api.interrupt(&id, until);
                        asked.insert(id, outcome);
                    }
                }
                Err(why) => {
                    unresolved.insert(id, why);
                }
            }
        }
    }
    let mut interrupted = Vec::new();
    let mut failed = BTreeMap::new();
    for (id, outcome) in asked {
        match outcome {
            Ok(()) => interrupted.push(id),
            Err(failure) => {
                failed.insert(id, failure.describe());
            }
        }
    }
    let mut view = format!("interrupted {} threads", interrupted.len());
    for id in &interrupted {
        let _ = write!(view, "\n{id}");
    }
    for (id, why) in &failed {
        let _ = write!(view, "\n{id} was not: {why}");
    }
    for (id, why) in &unresolved {
        let _ = write!(view, "\n{id} unresolved: {why}");
    }
    let reply = match unresolved
        .values()
        .next()
        .or_else(|| failed.values().next())
    {
        Some(why) => Reply::new(Reason::Changed, format!("some may still run: {why}")),
        None => Reply::new(Reason::Done, ""),
    };
    reply
        .view(view)
        .facts(&json!({"interrupted": interrupted, "failed": failed, "unresolved": unresolved}))
}
