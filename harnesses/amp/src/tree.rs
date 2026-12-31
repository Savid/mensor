//! Whose the threads are that work now. One that Amp leads back to a thread of this session's is one of its helpers. One
//! whose way up ends elsewhere is not. For any other it cannot be told, which is never taken for either.

use std::collections::BTreeMap;
use std::time::Instant;

use crate::STARTING;
use crate::api::{Api, Failure, Turn};
use crate::halt::Pace;
use crate::time;

/// How long a thread that has never reported is taken to be starting. After that it will not.
const START_MS: u64 = 600_000;

/// Whose a thread is.
pub(crate) enum Whose {
    /// This thread's, so many steps up.
    Ours(String, usize),
    Others,
    /// It cannot be told, and why.
    Unsure(String),
}

/// Threads of the account that may be under one of this session's, and why that cannot be told.
pub(crate) type Unsure = BTreeMap<String, String>;

/// The threads that work, or did until just now, and why more may.
pub(crate) type Live = (BTreeMap<String, Turn>, Unsure);

#[derive(Default)]
pub(crate) struct Tree {
    /// The thread that started each, if one of the account's did. It never changes.
    above: BTreeMap<String, Option<String>>,
    /// The threads of which Amp did not say, and why not.
    unread: BTreeMap<String, String>,
    /// The threads that had yet to report when the plain list was last read.
    starting: BTreeMap<String, Turn>,
}

impl Tree {
    /// The account's threads that work, those that are starting, and those whose turn ended so short a time ago that its
    /// report may still be on its way. The way up from each has been asked for.
    pub(crate) fn live(&mut self, api: &Api, pace: &Pace, until: Instant) -> Result<Live, Failure> {
        let mut live = api.live(until)?;
        // What works is interrupted after all this, so no part of it may take all the time left.
        let brief = || {
            let left = until.saturating_duration_since(Instant::now());
            Instant::now() + pace.ask.min(left / 2)
        };
        let now = time::now();
        let mut unsure = Unsure::new();
        // The live list has a thread from its first report on, the plain list, which trails, before that.
        match api.threads(None, brief()) {
            Ok(list) => {
                self.starting.clear();
                for meta in list.items {
                    let new = meta.created.filter(|at| now.abs_diff(*at) < START_MS);
                    if let (None, Some(at)) = (&meta.state, new) {
                        let state = STARTING.to_owned();
                        self.starting.insert(meta.id.clone(), Turn { state, at });
                    }
                    // Amp gives no parent once that is deleted.
                    let above = self.above.entry(meta.id).or_default();
                    *above = meta.parent.or(above.take());
                }
            }
            Err(failure) => {
                unsure.insert("a thread just started".to_owned(), failure.describe());
            }
        }
        for (id, turn) in &self.starting {
            live.entry(id.clone()).or_insert_with(|| turn.clone());
        }
        let quiet = pace.quiet.as_millis();
        live.retain(|_, turn| {
            turn.works() || turn.state == "idle" && u128::from(now.abs_diff(turn.at)) < quiet
        });
        self.learn(api, live.keys(), brief());
        Ok((live, unsure))
    }

    /// Asks Amp for the way up from each of `ids`, as far as it is not known. A thread it said nothing of before is asked
    /// for last, so that one with no answer keeps no other from its own for long.
    pub(crate) fn learn<'a>(
        &mut self,
        api: &Api,
        ids: impl Iterator<Item = &'a String>,
        until: Instant,
    ) {
        let ids: Vec<_> = ids.collect();
        let mut before = std::mem::take(&mut self.unread);
        while Instant::now() < until {
            let unknown = ids.iter().filter_map(|id| self.walk(id, |_| false).err());
            let Some(id) = unknown.min_by_key(|id| before.contains_key(id)) else {
                break;
            };
            before.remove(&id);
            match api.glance(&id, until) {
                Ok(meta) => {
                    self.above.insert(id, meta.parent);
                }
                // One above that the key cannot read is not this session's: that runs its threads as the key's owner.
                // Amp listed those of `ids` to the key, so of them it says nothing.
                Err(Failure::Status(404, _)) if !ids.contains(&&id) => {
                    self.above.insert(id, None);
                }
                Err(failure) => {
                    self.unread.insert(id, failure.describe());
                }
            }
        }
        before.append(&mut self.unread);
        self.unread = before;
    }

    /// Whose `id` is: that of the nearest thread that `is` accepts from it upwards, itself included.
    pub(crate) fn whose(&self, id: &str, is: impl Fn(&str) -> bool) -> Whose {
        self.walk(id, is)
            .unwrap_or_else(|at| Whose::Unsure(format!("{at} was not asked for")))
    }

    /// The same, or the thread on the way up that Amp has not been asked for.
    fn walk(&self, id: &str, is: impl Fn(&str) -> bool) -> Result<Whose, String> {
        let mut way = vec![id];
        loop {
            let at = way[way.len() - 1];
            if is(at) {
                return Ok(Whose::Ours(at.to_owned(), way.len() - 1));
            }
            match self.above.get(at) {
                Some(Some(parent)) if !way.contains(&parent.as_str()) => way.push(parent),
                Some(_) => return Ok(Whose::Others),
                None => match self.unread.get(at) {
                    Some(why) => return Ok(Whose::Unsure(format!("{at}: {why}"))),
                    None => return Err(at.to_owned()),
                },
            }
        }
    }
}
