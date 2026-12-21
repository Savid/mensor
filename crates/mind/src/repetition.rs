//! Detect repeated foreground tool exchanges in a bounded journal suffix.
//! Comparisons use retained image digests, even after image bytes are shed.

use mensor_protocol::Name;
use serde_json::Value;

use crate::{Image, Item, Outcome};

// Require four attempts. Retain enough exchanges for four-operation
// cycles, allowing a step, a call, a result and two trim records per call.
const ATTEMPTS: usize = 4;
const MAX_PERIOD: usize = 4;
const MAX_CALLS: usize = MAX_PERIOD * ATTEMPTS;
const MAX_ITEMS: usize = MAX_CALLS * 5;

/// An outstanding stop is a property of the stored turn, including while
/// a summary is being written or a failure that may pass is waited out. A
/// new prompt supersedes it.
pub(crate) fn finishing(items: &[Item]) -> bool {
    items
        .iter()
        .rev()
        .find_map(|item| match item {
            Item::Stalled { .. } => Some(true),
            Item::Summary { .. }
            | Item::Failed {
                retry_ms: Some(_), ..
            }
            | Item::Trimmed { .. }
            | Item::ImagesTrimmed { .. }
            | Item::Attached { .. }
            | Item::Released { .. }
            | Item::Returned { .. }
            | Item::Switched(_) => None,
            _ => Some(false),
        })
        .unwrap_or_default()
}

struct Exchange<'a> {
    hand: &'a Name,
    capability: &'a str,
    operation: &'a str,
    input: &'a Value,
    result: &'a Outcome,
    step: usize,
}

// Compare borrowed results in place. A single changed field may be a
// reference consumed by a later call. More changes are evidence of progress.
enum Change<'a> {
    Same,
    One(&'a str, &'a Value, &'a Value),
    Other,
}

fn changes<'a>(
    new: &'a Value,
    old: &'a Value,
    ignore: impl Fn(&str, &Value, &Value) -> bool,
) -> Change<'a> {
    let (Some(a), Some(b)) = (new.as_object(), old.as_object()) else {
        return if new == old {
            Change::Same
        } else {
            Change::Other
        };
    };
    if a.len() != b.len() {
        return Change::Other;
    }
    let mut change = Change::Same;
    for (key, value) in a {
        let Some(previous) = b.get(key) else {
            return Change::Other;
        };
        if value != previous && !ignore(key, value, previous) {
            if !matches!(change, Change::Same) {
                return Change::Other;
            }
            change = Change::One(key, value, previous);
        }
    }
    change
}

fn harness(output: &Value) -> bool {
    output["trace"].is_array()
        && output["facts"].is_object()
        && output["view"].is_string()
        && output.get("stopped").is_some()
        && output.get("code").is_some()
}

fn frame(facts: &Value) -> bool {
    facts["frame"].is_string() && facts["width"].is_number() && facts["height"].is_number()
}

// Only sourced facts carry an observation clock. A field called "at"
// elsewhere can be meaningful (for example a playback position).
fn clock_only(new: &Value, old: &Value) -> bool {
    matches!(new["source"].as_str(), Some("seen" | "remembered" | "told"))
        && new.get("value").is_some()
        && matches!(
            changes(new, old, |_, _, _| false),
            Change::One("at", Value::Number(_), Value::Number(_))
        )
}

fn compare<'a>(new: &'a Value, old: &'a Value, image: bool) -> Change<'a> {
    if !harness(new) || !harness(old) {
        return changes(new, old, |_, _, _| false);
    }
    let (a, b) = (&new["facts"], &old["facts"]);
    // A frame id changes even when the pixels do not. A JSON mirror
    // of the facts adds no evidence. Traces include timings in free text.
    let frames = image && frame(a) && frame(b);
    let outer = changes(new, old, |key, left, right| match key {
        "facts" | "trace" => true,
        "view" if frames => left == &a.to_string() && right == &b.to_string(),
        _ => false,
    });
    let facts = changes(a, b, |key, l, r| {
        (frames && key == "frame") || clock_only(l, r)
    });
    match (outer, facts) {
        (Change::Same, Change::One(_, Value::Object(_), _)) => Change::Other,
        (Change::Same, change) | (change, Change::Same) => change,
        _ => Change::Other,
    }
}

fn same_images(left: &[Image], right: &[Image]) -> bool {
    !left.is_empty()
        && left
            .iter()
            .map(|i| &i.sha256)
            .eq(right.iter().map(|i| &i.sha256))
}

// A result can wrap its reference one level deep. A changed string is
// evidence of renewal only when the next input actually used it.
fn reference(change: Change<'_>) -> Option<(&str, &str)> {
    let field = match change {
        Change::One(_, next @ Value::Object(_), prior) => changes(next, prior, |_, _, _| false),
        other => other,
    };
    match field {
        Change::One(key, Value::String(_), Value::String(previous)) => Some((key, previous)),
        _ => None,
    }
}

// A reference can pass directly to the next operation (look then tap)
// or to the next invocation of the same operation in a cycle.
fn issued(source: &Exchange<'_>, call: &Exchange<'_>, key: &str, value: &Value) -> bool {
    source.hand == call.hand
        && source.capability == call.capability
        && matches!(source.result, Outcome::Shown { output, .. } if output.get(key) == Some(value)
           || output.as_object().is_some_and(|obj| obj.values().any(|v| v.get(key) == Some(value))))
}

// Exchanges are newest first. Compare arguments separately from results:
// the operation consuming a frame might not return a frame of its own.
fn repeats(run: &[Exchange<'_>], newer: usize, older: usize) -> bool {
    let (a, b) = (&run[newer], &run[older]);
    if (a.hand, a.capability, a.operation) != (b.hand, b.capability, b.operation) {
        return false;
    }
    if a.input != b.input {
        let Change::One(key, current @ Value::String(_), Value::String(_)) =
            changes(a.input, b.input, |_, _, _| false)
        else {
            return false;
        };
        if !(issued(b, a, key, current) || issued(&run[newer + 1], a, key, current)) {
            return false;
        }
    }
    let change = match (a.result, b.result) {
        (
            Outcome::Shown { output, media },
            Outcome::Shown {
                output: old,
                media: prior,
            },
        ) => {
            if !same_images(media, prior) {
                return false;
            }
            compare(output, old, true)
        }
        (Outcome::Output(output), Outcome::Output(old)) => {
            return matches!(compare(output, old, false), Change::Same);
        }
        _ => return a.result == b.result,
    };
    if matches!(change, Change::Same) {
        return true;
    }
    let Some((key, value)) = reference(change) else {
        return false;
    };
    let consumed = |call: &Exchange<'_>| {
        call.hand == b.hand
            && call.capability == b.capability
            && call.input.get(key).and_then(Value::as_str) == Some(value)
    };
    consumed(a) || consumed(&run[older - 1])
}

// Changing targets or operation names cannot mask a run of identical
// visual results. A changed result may be progress invisible on screen.
fn stalled(calls: &[Exchange<'_>]) -> bool {
    let Some(first) = calls.first() else {
        return false;
    };
    let mut image = None;
    let mut failure = None;
    let mut errors = 0;
    let mut views = 0;
    let mut identical = true;
    for call in calls {
        if call.hand != first.hand || call.capability != first.capability {
            break;
        }
        // Waits with different budgets or predicates are distinct attempts.
        // Exact repeats and cycles still go through repeats() below.
        if call.operation == "wait" {
            break;
        }
        match call.result {
            Outcome::Shown { media, output } => {
                if let Some((prior, original)) = image.replace((media, output)) {
                    if !same_images(media, prior) {
                        break;
                    }
                    identical &= matches!(compare(output, original, true), Change::Same);
                }
                views += 1;
            }
            Outcome::Error(error) if *failure.get_or_insert(error) == error => {
                errors += 1;
            }
            _ => break,
        }
        if call.step + 1 >= ATTEMPTS
            && ((views >= ATTEMPTS && identical) || (views >= 2 && errors >= 3))
        {
            return true;
        }
    }
    false
}

/// Read completed foreground calls, including consecutive calls in one
/// step. An unrelated record, background call or unmatched pair ends the run.
pub(crate) fn visual_loop(items: &[Item]) -> bool {
    let mut tail = items.iter().rev().take(MAX_ITEMS).filter(|item| {
        !matches!(
            item,
            Item::ImagesTrimmed { .. }
                | Item::Trimmed { .. }
                | Item::Attached { .. }
                | Item::Released { .. }
        )
    });
    let mut calls = Vec::new();
    let mut step = 0;
    for _ in 0..MAX_CALLS {
        let mut item = tail.next();
        if matches!(item, Some(Item::Step { .. })) {
            step += 1;
            item = tail.next();
        }
        let Some(Item::Outcome {
            call: Some(call),
            outcome,
            ..
        }) = item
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
        if call != id {
            break;
        }
        calls.push(Exchange {
            hand,
            capability,
            operation,
            input,
            result: outcome,
            step,
        });
    }
    stalled(&calls)
        || (1..=MAX_PERIOD).any(|period| {
            let Some(run) = calls.get(..ATTEMPTS * period) else {
                return false;
            };
            run.last().is_some_and(|call| call.step + 1 >= ATTEMPTS)
                && run[..period]
                    .iter()
                    .any(|r| matches!(r.result, Outcome::Shown { .. }))
                && (period..run.len()).all(|older| repeats(run, older - period, older))
        })
}
