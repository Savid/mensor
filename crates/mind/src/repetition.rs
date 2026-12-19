//! Detect a short loop at the end of the journal. Only single foreground
//! calls count. A prompt, another hand, a batch or a new observation breaks it.

use mensor_protocol::Name;
use serde_json::Value;

use crate::{Image, Item, Outcome};

struct Round<'a> {
    hand: &'a Name,
    capability: &'a str,
    operation: &'a str,
    input: &'a Value,
    result: &'a Outcome,
}

impl Round<'_> {
    fn repeats(&self, older: &Self) -> bool {
        if (self.hand, self.capability, self.operation)
            != (older.hand, older.capability, older.operation)
        {
            return false;
        }
        match (self.result, older.result) {
            (
                Outcome::Shown { output, media },
                Outcome::Shown {
                    output: old,
                    media: prior,
                },
            ) => same_images(media, prior) && same_exchange(self.input, older.input, output, old),
            _ => self.input == older.input && self.result == older.result,
        }
    }
}

fn same_images(left: &[Image], right: &[Image]) -> bool {
    !left.is_empty()
        && left
            .iter()
            .map(|i| &i.sha256)
            .eq(right.iter().map(|i| &i.sha256))
}

// A tool can replace its single-use reference with every observation.
// Ignore one changing string only when the input has the same field and
// both replies issue a reference there. Everything else must match.
fn same_exchange(input: &Value, prev: &Value, output: &Value, old: &Value) -> bool {
    if input == prev && output == old {
        return true;
    }
    let (Some(fields), Some(before)) = (input.as_object(), prev.as_object()) else {
        return false;
    };
    let mut changed = fields.iter().filter(|(k, v)| before.get(*k) != Some(*v));
    let Some((key, value)) = changed.next() else {
        return false;
    };
    fields.len() == before.len()
        && changed.next().is_none()
        && value.is_string()
        && prev[key].is_string()
        && renewed(output, old, key, value, 1)
}

// The result may be wrapped in a reply object. Look only one level in.
fn renewed(new: &Value, old: &Value, key: &str, value: &Value, depth: u8) -> bool {
    let (Some(a), Some(b)) = (new.as_object(), old.as_object()) else {
        return false;
    };
    if a.len() != b.len() {
        return false;
    }
    let mut changed = a.iter().filter(|(k, v)| b.get(*k) != Some(*v));
    let Some((field, next)) = changed.next() else {
        return false;
    };
    if changed.next().is_some() {
        return false;
    }
    if field == key {
        return next.is_string() && b.get(field) == Some(value);
    }
    depth > 0 && renewed(next, &old[field], key, value, depth - 1)
}

// Switching operations can mask a stall. Look back only within the same
// hand and capability. Require identical visual evidence. An ordinary
// result can carry progress invisible on screen, so it ends this run.
fn stalled(rounds: &[Round<'_>]) -> bool {
    let Some(first) = rounds.first() else {
        return false;
    };
    let mut image = None;
    let mut failure = None;
    let mut errors = 0;
    let mut views = 0;
    let mut mixed = false;
    let mut identical = true;
    for r in rounds {
        if r.hand != first.hand || r.capability != first.capability {
            break;
        }
        mixed |= r.operation != first.operation;
        match r.result {
            Outcome::Shown { media, output } => {
                let (prior, original) = image.get_or_insert((media, output));
                if !same_images(media, prior) {
                    break;
                }
                identical &= output == *original;
                views += 1;
            }
            Outcome::Error(error) if *failure.get_or_insert(error) == error => errors += 1,
            _ => break,
        }
        if (views >= 4 && mixed && identical) || (views >= 2 && errors >= 3) {
            return true;
        }
    }
    false
}

/// Four repeats of a short sequence, or a stall across operations.
/// Image trims keep the digests used here.
pub(crate) fn visual_loop(items: &[Item]) -> bool {
    let mut tail = items
        .iter()
        .rev()
        .take(80)
        .filter(|item| !matches!(item, Item::ImagesTrimmed { .. } | Item::Trimmed { .. }));
    let mut rounds = Vec::new();
    for _ in 0..16 {
        let Some(Item::Outcome {
            call: Some(call),
            outcome,
            ..
        }) = tail.next()
        else {
            break;
        };
        let Some(Item::Call {
            id,
            hand,
            capability,
            operation,
            input,
            background: false,
            ..
        }) = tail.next()
        else {
            break;
        };
        if id != call || !matches!(tail.next(), Some(Item::Step { .. })) {
            break;
        }
        rounds.push(Round {
            hand,
            capability,
            operation,
            input,
            result: outcome,
        });
    }
    stalled(&rounds)
        || (1..=4).any(|period| {
            let Some(run) = rounds.get(..4 * period) else {
                return false;
            };
            run[..period]
                .iter()
                .any(|r| matches!(r.result, Outcome::Shown { .. }))
                && run
                    .iter()
                    .zip(&run[period..])
                    .all(|(new, old)| new.repeats(old))
        })
}
