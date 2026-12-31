//! Whose the threads are that work now. One that Amp leads back to a thread of this session's is one of its helpers. One
//! whose way up ends elsewhere is not. For any other it cannot be told, which is never taken for either.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

use crate::api::{Api, Failure, Turn};
use crate::halt::Pace;
use crate::time;

/// How old a thread is before Amp's word that nothing started it is kept.
const YOUNG_MS: u64 = 60_000;
/// How many threads are asked for at once, so that one with no answer does not hold up the others.
const AT_ONCE: usize = 16;

/// What Amp said is above a thread.
enum Above {
    /// The thread that started it, which never changes.
    Thread(String),
    /// None.
    Nothing,
    /// None, but the thread is young.
    NothingYet,
    /// It did not say: why not.
    Unread(String),
}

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

#[derive(Default)]
pub(crate) struct Tree {
    above: BTreeMap<String, Above>,
    /// The ledger's helpers and the threads they were found under, for when Amp gives one no parent any more.
    found: BTreeMap<String, String>,
}

impl Tree {
    /// Remembers that `helper` was found under `root`.
    pub(crate) fn found(&mut self, helper: &str, root: &str) {
        self.found.insert(helper.to_owned(), root.to_owned());
    }

    /// The account's threads that work, and those whose turn ended so short a time ago that its report may still be on
    /// its way. The way up from each has been asked for.
    pub(crate) fn live(
        &mut self,
        api: &Api,
        pace: &Pace,
        until: Instant,
    ) -> Result<BTreeMap<String, Turn>, Failure> {
        let mut live = api.live(until)?;
        let (now, quiet) = (time::now(), pace.quiet.as_millis());
        live.retain(|_, turn| {
            turn.works() || turn.state == "idle" && u128::from(now.abs_diff(turn.at)) < quiet
        });
        self.learn(api, live.keys(), until.min(Instant::now() + pace.ask));
        Ok(live)
    }

    /// Asks Amp for the way up from each of `ids`, as far as it is not known.
    pub(crate) fn learn<'a>(
        &mut self,
        api: &Api,
        ids: impl Iterator<Item = &'a String>,
        until: Instant,
    ) {
        self.above
            .retain(|_, above| matches!(above, Above::Thread(_) | Above::Nothing));
        let ids: Vec<_> = ids.collect();
        loop {
            let next = |id: &&String| self.walk(id, |_| false).err();
            let ask: Vec<_> = (ids.iter().filter_map(next))
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect();
            if ask.is_empty() {
                return;
            }
            let at = AtomicUsize::new(0);
            let asker = || {
                let mut told = Vec::new();
                while let Some(id) = ask.get(at.fetch_add(1, Ordering::Relaxed)) {
                    told.push((id.clone(), above(api, id, until)));
                }
                told
            };
            let told: Vec<_> = std::thread::scope(|scope| {
                let askers: Vec<_> = (0..ask.len().min(AT_ONCE))
                    .map(|_| scope.spawn(asker))
                    .collect();
                (askers.into_iter())
                    .flat_map(|asker| asker.join().unwrap_or_default())
                    .collect()
            });
            self.above.extend(told);
            for id in ask {
                (self.above.entry(id)).or_insert_with(|| Above::Unread("not asked".to_owned()));
            }
        }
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
            let (parent, why) = match self.above.get(at) {
                None => return Err(at.to_owned()),
                Some(Above::Thread(parent)) => (Some(parent), None),
                Some(Above::Unread(why)) => (self.found.get(at), Some(why)),
                Some(Above::Nothing | Above::NothingYet) => (self.found.get(at), None),
            };
            match (parent, why) {
                (Some(parent), _) if !way.contains(&parent.as_str()) => way.push(parent),
                (None, Some(why)) => return Ok(Whose::Unsure(format!("{at}: {why}"))),
                _ => return Ok(Whose::Others),
            }
        }
    }
}

fn above(api: &Api, id: &str, until: Instant) -> Above {
    match api.glance(id, until) {
        Err(failure) => Above::Unread(failure.describe()),
        Ok(meta) => match (meta.parent, meta.created) {
            (Some(parent), _) => Above::Thread(parent),
            (None, Some(at)) if time::now() > at.saturating_add(YOUNG_MS) => Above::Nothing,
            (None, _) => Above::NothingYet,
        },
    }
}
