//! What a fork or a spawn makes: its children's names, their shares of
//! the fork budget, and the first items of each.

use std::collections::{BTreeMap, BTreeSet};

use mensor_protocol::{CallId, Name};

use crate::{Item, MindRecord, Origin};

/// A child mind for the host to make, before it performs anything after.
///
/// The child shares the first `inherited` items of its parent's history,
/// which end with the call that cloned its hand, or none for a spawn's,
/// and starts with `items` of its own. A host that makes a child it already
/// made, because it stopped before the parent stored the fork, finds it
/// made.
#[derive(Clone, Debug, PartialEq)]
pub struct Fork {
    /// The child's name.
    pub name: Name,
    /// Its parent.
    pub parent: Name,
    /// How many of the parent's items it shares.
    pub inherited: u64,
    /// Its first items of its own.
    pub items: Vec<Item>,
}

/// The name of child `index` of a fork by the call `call` of the mind
/// `parent`, made on a hand whose boot is `boot`: `<root>.<code>`, where
/// `<root>` is `parent` up to its first `.` and `<code>` eight base-32
/// characters of a hash of all four. The same fork names its children the
/// same way every time, and a name stays the same length at any depth. The
/// boot tells apart the same fork of a mind made anew under the same name,
/// whose hand may still hold copies made for the last one's children.
pub(crate) fn child_name(parent: &Name, boot: &str, call: CallId, index: usize) -> Option<Name> {
    const ALPHABET: &[u8; 32] = b"abcdefghijklmnopqrstuvwxyz234567";
    let index = u64::try_from(index).unwrap_or(u64::MAX);
    let bytes = parent.as_str().bytes().chain([0]);
    let bytes = bytes.chain(boot.bytes()).chain([0]);
    let hash = fnv1a(bytes.chain(call.to_le_bytes()).chain(index.to_le_bytes()));
    let code: String = (0..8)
        .map(|at| char::from(ALPHABET[usize::try_from((hash >> (at * 5)) & 31).unwrap_or(0)]))
        .collect();
    Name::new(format!("{}.{code}", parent.root())).ok()
}

/// The 64-bit FNV-1a hash of `bytes`: fixed, so what is made from it never
/// depends on a build.
pub(crate) fn fnv1a(bytes: impl IntoIterator<Item = u8>) -> u64 {
    bytes.into_iter().fold(0xcbf2_9ce4_8422_2325, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01b3)
    })
}

/// How a mind with `left` forks shares what remains after it forks
/// `children`: each child's share, and its own. What remains is split
/// evenly between the mind and its children, the mind keeping what does not
/// divide. `children` is at most `left`. A mind with no limit gives its
/// children none either: nothing is split.
pub(crate) fn shares(left: Option<u64>, children: u64) -> (Option<u64>, Option<u64>) {
    let Some(left) = left else {
        return (None, None);
    };
    let remains = left.saturating_sub(children);
    let share = remains / (children + 1);
    (Some(share), Some(remains - share * children))
}

/// The minds of `live`, those that have not ended, with a fork ancestor that
/// has: each that a host ends before it opens. A mind ends the children it
/// forked or spawned once its own end is stored, and they theirs, so a host
/// that stopped in between leaves them so. `minds` is every mind, as a store
/// lists them; a mind made from another's history has no parent.
pub fn orphans(minds: &[MindRecord], live: &[Name]) -> Vec<Name> {
    let live: BTreeSet<&Name> = live.iter().collect();
    let parents: BTreeMap<&Name, &Name> = minds
        .iter()
        .filter_map(|mind| match &mind.origin {
            Origin::Fork { parent, .. } => Some((&mind.name, parent)),
            Origin::Root | Origin::From { .. } => None,
        })
        .collect();
    let known: BTreeSet<&Name> = minds.iter().map(|mind| &mind.name).collect();
    minds
        .iter()
        .map(|mind| &mind.name)
        .filter(|mind| live.contains(mind))
        .filter(|mind| {
            let mut at = *mind;
            while let Some(parent) = parents.get(at) {
                if known.contains(parent) && !live.contains(parent) {
                    return true;
                }
                at = parent;
            }
            false
        })
        .cloned()
        .collect()
}

/// `name`, every mind it forked or spawned, and theirs, each after its
/// parent: what is deleted with it. `minds` is every mind, as a store lists
/// them; a mind made from another's history is no kin of it.
pub fn descent(minds: &[MindRecord], name: &Name) -> Vec<Name> {
    let mut children: BTreeMap<&Name, Vec<&Name>> = BTreeMap::new();
    for mind in minds {
        if let Origin::Fork { parent, .. } = &mind.origin {
            children.entry(parent).or_default().push(&mind.name);
        }
    }
    let mut descent = vec![name];
    let mut at = 0;
    while let Some(mind) = descent.get(at) {
        descent.extend(children.remove(mind).unwrap_or_default());
        at += 1;
    }
    descent.into_iter().cloned().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn name(name: &str) -> Name {
        Name::new(name).unwrap()
    }

    #[test]
    fn a_child_is_named_from_its_root_the_same_way_every_time() {
        let first = child_name(&name("m"), "b", 7, 0).unwrap();
        assert_eq!(first, child_name(&name("m"), "b", 7, 0).unwrap());
        // Nor do those of a mind made anew, on a hand started since.
        assert_ne!(first, child_name(&name("m"), "c", 7, 0).unwrap());
        // No two children of one mind's forks share a name.
        let mut names = std::collections::BTreeSet::new();
        for call in 1..=64 {
            for index in 0..16 {
                assert!(names.insert(child_name(&name("m"), "b", call, index).unwrap()));
            }
        }
        assert!(first.as_str().starts_with("m.") && first.as_str().len() == 10);

        // A grandchild keeps the root and the length.
        let grandchild = child_name(&first, "b", 3, 0).unwrap();
        assert!(grandchild.as_str().starts_with("m.") && grandchild.as_str().len() == 10);
        assert_ne!(grandchild, first);

        let longest = name(&"x".repeat(Name::ROOT_MAX_LEN));
        assert_eq!(
            child_name(&longest, "b", 1, 0).unwrap().as_str().len(),
            Name::MAX_LEN
        );
    }

    #[test]
    fn a_mind_is_ended_and_deleted_with_each_child_it_made_and_theirs_and_no_other() {
        let fork = |child: &str, parent: &str| MindRecord {
            origin: Origin::Fork {
                parent: name(parent),
                inherited: 3,
            },
            ..MindRecord::root(name(child))
        };
        let from = MindRecord {
            origin: Origin::From {
                from: crate::MadeFrom {
                    mind: name("m"),
                    at: 2,
                    hand: name("a1"),
                },
            },
            ..MindRecord::root(name("r"))
        };
        let minds = [
            MindRecord::root(name("m")),
            fork("m.aaaaaaaa", "m"),
            fork("m.bbbbbbbb", "m.aaaaaaaa"),
            fork("m.cccccccc", "m"),
            from,
            MindRecord::root(name("k")),
            fork("k.aaaaaaaa", "k"),
        ];
        let live = |names: &[&str]| names.iter().map(|live| name(live)).collect::<Vec<_>>();
        // m ended, and its child m.cccccccc too: its live child is ended,
        // and that child's child with it, and a mind made from m is none.
        let after_m = live(&["m.aaaaaaaa", "m.bbbbbbbb", "r", "k", "k.aaaaaaaa"]);
        assert_eq!(
            orphans(&minds, &after_m),
            [name("m.aaaaaaaa"), name("m.bbbbbbbb")]
        );
        let after_child = live(&["m.bbbbbbbb", "r", "k", "k.aaaaaaaa"]);
        assert_eq!(orphans(&minds, &after_child), [name("m.bbbbbbbb")]);
        assert!(orphans(&minds, &live(&["r", "k", "k.aaaaaaaa"])).is_empty());

        // Those deleted with m are every one it made, and theirs.
        assert_eq!(
            descent(&minds, &name("m")),
            live(&["m", "m.aaaaaaaa", "m.cccccccc", "m.bbbbbbbb"])
        );
        assert_eq!(
            descent(&minds, &name("m.aaaaaaaa")),
            live(&["m.aaaaaaaa", "m.bbbbbbbb"])
        );
    }

    #[test]
    fn what_remains_of_a_budget_is_split_evenly() {
        assert_eq!(shares(Some(64), 2), (Some(20), Some(22)));
        assert_eq!(shares(Some(64), 1), (Some(31), Some(32)));
        assert_eq!(shares(Some(3), 3), (Some(0), Some(0)));
        assert_eq!(shares(Some(10), 8), (Some(0), Some(2)));
    }

    #[test]
    fn no_limit_is_never_split() {
        assert_eq!(shares(None, 8), (None, None));
        // However many generations take over from the one before.
        let mut left = None;
        for _ in 0..100 {
            left = shares(left, 8).0;
        }
        assert_eq!(left, None);
    }
}
