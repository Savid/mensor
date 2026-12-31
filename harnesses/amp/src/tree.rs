//! Which thread started which. A thread that Amp leads back to one of this session's is one of its helpers, and nothing
//! else is: what cannot be read is an error, never a yes.

use std::collections::BTreeMap;
use std::time::Instant;

use crate::api::{Api, Failure};
use crate::time;

/// How old a thread is before Amp's word that nothing started it is kept.
const YOUNG_MS: u64 = 60_000;

/// The parents Amp has told, which never change.
#[derive(Default)]
pub(crate) struct Tree {
    parents: BTreeMap<String, Option<String>>,
    /// The ledger's helpers and the threads they were found under, for when Amp gives one no parent any more.
    found: BTreeMap<String, String>,
}

impl Tree {
    /// Remembers that `helper` was found under `root`.
    pub(crate) fn found(&mut self, helper: &str, root: &str) {
        self.found.insert(helper.to_owned(), root.to_owned());
    }

    /// The nearest thread that `is` accepts from `id` upwards, `id` itself included, and how far up it is. The way ends
    /// at a thread with no parent, at one Amp does not have or show, and where it would go round.
    pub(crate) fn up(
        &mut self,
        api: &Api,
        id: &str,
        is: impl Fn(&str) -> bool,
        until: Instant,
    ) -> Result<Option<(String, usize)>, Failure> {
        let mut way = vec![id.to_owned()];
        loop {
            let at = &way[way.len() - 1];
            if is(at) {
                return Ok(Some((at.clone(), way.len() - 1)));
            }
            let parent = self.parent(api, at, until)?;
            match parent.or_else(|| self.found.get(at).cloned()) {
                Some(parent) if !way.contains(&parent) => way.push(parent),
                _ => return Ok(None),
            }
        }
    }

    fn parent(&mut self, api: &Api, id: &str, until: Instant) -> Result<Option<String>, Failure> {
        if let Some(parent) = self.parents.get(id) {
            return Ok(parent.clone());
        }
        let meta = match api.metadata(id, until) {
            Ok(meta) => meta,
            // This key's own threads can be read, so one that Amp will not show is none of them.
            Err(Failure::Status(400..=428 | 430..=499, _)) => return Ok(None),
            Err(failure) => return Err(failure),
        };
        let old = (meta.created).is_some_and(|at| time::now() > at.saturating_add(YOUNG_MS));
        if meta.parent.is_some() || old {
            self.parents.insert(id.to_owned(), meta.parent.clone());
        }
        Ok(meta.parent)
    }
}
