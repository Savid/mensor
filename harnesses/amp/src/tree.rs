//! Whose the threads are that work now. One that Amp leads back to a thread of this session's is one of its helpers. One
//! whose way up ends elsewhere is not. For any other it cannot be told, which is never taken for either.

use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};

use crate::STARTING;
use crate::api::{Api, Failure, Meta, Turn};
use crate::halt::Pace;
use crate::time;

/// How old a thread is before Amp's word that nothing started it is kept.
const YOUNG_MS: u64 = 60_000;
/// How long a thread that has never reported is taken to be starting. After that it will not.
pub(crate) const START_MS: u64 = 600_000;
/// How many threads are asked for at once.
const AT_ONCE: usize = 16;

/// What Amp said is above a thread.
enum Above {
    /// The thread that started it, which never changes.
    Thread(String),
    Nothing,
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

/// The threads that work, or did until just now, and why more may.
pub(crate) type Live = (BTreeMap<String, Turn>, Unsure);

#[derive(Default)]
pub(crate) struct Tree {
    above: BTreeMap<String, Above>,
    /// When to ask again for what may change, and how often it was asked for.
    again: BTreeMap<String, (Instant, u32)>,
    /// The threads that had yet to report when the plain list was last read.
    starting: BTreeMap<String, Turn>,
}

impl Tree {
    /// Asks anew for all that may change, at the start of a command.
    pub(crate) fn forget(&mut self) {
        for id in std::mem::take(&mut self.again).keys() {
            self.above.remove(id);
        }
    }

    /// The account's threads that work, those that are starting, and those whose turn ended so short a time ago that its
    /// report may still be on its way. The way up from each has been asked for.
    pub(crate) fn live(&mut self, api: &Api, pace: &Pace, until: Instant) -> Result<Live, Failure> {
        let mut live = api.live(until)?;
        let now = time::now();
        let mut unsure = Unsure::new();
        // The live list has a thread from its first report on, the plain list, which trails, before that. What works is
        // interrupted after this, so it never takes all the time left.
        let left = until.saturating_duration_since(Instant::now());
        match api.threads(None, Instant::now() + pace.ask.min(left / 2)) {
            Ok(list) => {
                self.starting.clear();
                for meta in list.items {
                    let new = meta.created.filter(|at| now.abs_diff(*at) < START_MS);
                    if let (None, Some(at)) = (&meta.state, new) {
                        let state = STARTING.to_owned();
                        self.starting.insert(meta.id.clone(), Turn { state, at });
                    }
                    // A parent stays the parent when it is deleted, though Amp then gives none.
                    if !matches!(self.above.get(&meta.id), Some(Above::Thread(_))) {
                        self.note(&meta.id, up(&meta));
                    }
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
        self.learn(api, live.keys(), until.min(Instant::now() + pace.ask));
        Ok((live, unsure))
    }

    /// Asks Amp for the way up from each of `ids`, as far as it is not known. What Amp did not say is asked for again
    /// after 1 s, then 2 s, and so on to 32 s.
    pub(crate) fn learn<'a>(
        &mut self,
        api: &Api,
        ids: impl Iterator<Item = &'a String>,
        until: Instant,
    ) {
        let now = Instant::now();
        for (id, _) in self.again.iter().filter(|(_, (at, _))| *at <= now) {
            self.above.remove(id);
        }
        let ids: Vec<_> = ids.collect();
        loop {
            let next = ids.iter().filter_map(|id| self.walk(id, |_| false).err());
            let ask: Vec<_> = next.collect::<BTreeSet<_>>().into_iter().collect();
            if ask.is_empty() {
                return;
            }
            for some in ask.chunks(AT_ONCE) {
                let told: Vec<_> = std::thread::scope(|scope| {
                    let ask = |id| scope.spawn(move || api.glance(id, until));
                    let asked: Vec<_> = some.iter().map(String::as_str).map(ask).collect();
                    asked.into_iter().map(|one| one.join().ok()).collect()
                });
                for (id, told) in some.iter().zip(told) {
                    let unread = |why| (Above::Unread(why), false);
                    let told = told
                        .map(|told| told.map_or_else(|f| unread(f.describe()), |meta| up(&meta)));
                    self.note(id, told.unwrap_or_else(|| unread("not asked".to_owned())));
                }
            }
        }
    }

    /// Keeps what is above `id`, for good or until it is time to ask again.
    fn note(&mut self, id: &str, (above, keep): (Above, bool)) {
        if keep {
            self.again.remove(id);
        } else {
            let tries = self.again.get(id).map_or(0, |(_, tries)| *tries);
            let at = Instant::now() + Duration::from_secs(1 << tries.min(5));
            self.again.insert(id.to_owned(), (at, tries + 1));
        }
        self.above.insert(id.to_owned(), above);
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
                None => return Err(at.to_owned()),
                Some(Above::Unread(why)) => return Ok(Whose::Unsure(format!("{at}: {why}"))),
                Some(Above::Thread(parent)) if !way.contains(&parent.as_str()) => way.push(parent),
                Some(Above::Thread(_) | Above::Nothing) => return Ok(Whose::Others),
            }
        }
    }
}

/// What `meta` says is above its thread, and whether that stays so.
fn up(meta: &Meta) -> (Above, bool) {
    if let Some(parent) = &meta.parent {
        return (Above::Thread(parent.clone()), true);
    }
    let old = |at: u64| time::now() > at.saturating_add(YOUNG_MS);
    (Above::Nothing, meta.created.is_some_and(old))
}
