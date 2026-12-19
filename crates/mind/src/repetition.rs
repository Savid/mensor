//! Detect repeated foreground tool exchanges in a bounded journal suffix.
//! Comparisons use retained image digests, even after image bytes are shed.

use std::borrow::Cow;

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
/// a summary is being written. A new prompt supersedes it.
pub(crate) fn finishing(items: &[Item]) -> bool {
    items
        .iter()
        .rev()
        .find_map(|item| match item {
            Item::Stalled { .. } => Some(true),
            Item::Summary { .. }
            | Item::Trimmed { .. }
            | Item::ImagesTrimmed { .. }
            | Item::Attached { .. }
            | Item::Released { .. }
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
    result: Observation<'a>,
    step: usize,
}

// Only the comparison sees this projection. Keep the journal and model
// reply intact, and never clone the bytes of an image.
#[derive(PartialEq)]
enum Observation<'a> {
    Shown {
        output: Cow<'a, Value>,
        raw: &'a Value,
        media: &'a [Image],
    },
    Output(Cow<'a, Value>),
    Other(&'a Outcome),
}

// Harness traces describe the execution, including durations in free text.
// A fact's clock is metadata only on the harness's sourced values. Ordinary
// output (including application fields named "at") remains significant.
fn comparable(output: &Value, image: bool) -> Cow<'_, Value> {
    let Some(fields) = output.as_object() else {
        return Cow::Borrowed(output);
    };
    let (
        Some(Value::Array(_)),
        Some(Value::Object(facts)),
        Some(Value::String(view)),
        Some(_),
        Some(_),
    ) = (
        fields.get("trace"),
        fields.get("facts"),
        fields.get("view"),
        fields.get("stopped"),
        fields.get("code"),
    )
    else {
        return Cow::Borrowed(output);
    };
    let mut stable = serde_json::Map::new();
    for (key, value) in fields {
        if !matches!(key.as_str(), "trace" | "facts") {
            stable.insert(key.clone(), value.clone());
        }
    }
    // A frame id authorizes input on one observation. It changes even
    // when the pixels do not. A JSON mirror of the facts adds no evidence.
    let mut facts = facts.clone();
    if let (true, Some(Value::String(_)), Some(Value::Number(_)), Some(Value::Number(_))) = (
        image,
        facts.get("frame"),
        facts.get("width"),
        facts.get("height"),
    ) {
        let mirror = output["facts"].to_string();
        if *view == mirror {
            stable.remove("view");
        }
        facts.remove("frame");
    }
    for fact in facts.values_mut().filter_map(Value::as_object_mut) {
        if let (Some("seen" | "remembered" | "told"), Some(_), Some(Value::Number(_))) = (
            fact.get("source").and_then(Value::as_str),
            fact.get("value"),
            fact.get("at"),
        ) {
            fact.remove("at");
        }
    }
    stable.insert("facts".into(), Value::Object(facts));
    Cow::Owned(Value::Object(stable))
}

fn same_images(left: &[Image], right: &[Image]) -> bool {
    !left.is_empty()
        && left
            .iter()
            .map(|i| &i.sha256)
            .eq(right.iter().map(|i| &i.sha256))
}

// Return the one field that changed. Extra fields, including nulls, count.
fn difference<'a>(new: &'a Value, old: &'a Value) -> Option<(&'a str, &'a Value, &'a Value)> {
    let (a, b) = (new.as_object()?, old.as_object()?);
    if a.len() != b.len() {
        return None;
    }
    let mut changes = a.iter().filter(|(k, v)| b.get(*k) != Some(*v));
    let (key, value) = changes.next()?;
    changes
        .next()
        .is_none()
        .then_some((key, value, b.get(key)?))
}

// A result can wrap its reference one level deep. A changed string is
// evidence of renewal only when the next input actually used it.
fn reference<'a>(new: &'a Value, old: &'a Value) -> Option<(&'a str, &'a str)> {
    let (key, next, prior) = difference(new, old)?;
    let (key, next, prior) = if next.is_object() {
        difference(next, prior)?
    } else {
        (key, next, prior)
    };
    next.as_str()?;
    Some((key, prior.as_str()?))
}

// A reference can pass directly to the next operation (look then tap)
// or to the next invocation of the same operation in a cycle.
fn issued(source: &Exchange<'_>, call: &Exchange<'_>, key: &str, value: &Value) -> bool {
    source.hand == call.hand
        && source.capability == call.capability
        && matches!(&source.result, Observation::Shown { raw: output, .. } if output.get(key) == Some(value)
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
        let Some((key, current @ Value::String(_), Value::String(_))) =
            difference(a.input, b.input)
        else {
            return false;
        };
        if !(issued(b, a, key, current) || issued(&run[newer + 1], a, key, current)) {
            return false;
        }
    }
    let (
        Observation::Shown { output, media, .. },
        Observation::Shown {
            output: old,
            media: prior,
            ..
        },
    ) = (&a.result, &b.result)
    else {
        return a.result == b.result;
    };
    if !same_images(media, prior) {
        return false;
    }
    if output == old {
        return true;
    }
    let Some((key, value)) = reference(output, old) else {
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
        match &call.result {
            Observation::Shown { media, output, .. } => {
                let (prior, original) = image.get_or_insert((media, output));
                if !same_images(media, prior) {
                    break;
                }
                identical &= output == *original;
                views += 1;
            }
            Observation::Other(Outcome::Error(error)) if *failure.get_or_insert(error) == error => {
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
            result: match outcome {
                Outcome::Shown { output, media } => Observation::Shown {
                    output: comparable(output, true),
                    raw: output,
                    media,
                },
                Outcome::Output(value) => Observation::Output(comparable(value, false)),
                other => Observation::Other(other),
            },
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
                    .any(|r| matches!(r.result, Observation::Shown { .. }))
                && (period..run.len()).all(|older| repeats(run, older - period, older))
        })
}
