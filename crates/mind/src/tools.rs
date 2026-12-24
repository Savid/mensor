//! The tools a mind shows its model, and what each one does.
//!
//! A hand's capabilities become tools, one per operation, whichever hands
//! offer it, and each takes a `hand` argument that says which hand runs it.
//! Hand names never appear in a definition, so the tools change only when a
//! new kind of capability arrives, and a model's cache of its prompt
//! survives hands coming and going.
//!
//! The mind has tools of its own: `fork`, `spawn`, `clone_hand` and
//! `release_hand`, shown while a hand can clone itself, `tell` and `wait`,
//! shown while a hand can clone itself or the mind has kin, `end`, shown
//! while a hand can clone itself or the mind has children, and
//! `background` and `cancel`, shown together while a hand has a tool.
//! Forking needs the first, so a fork leaves its tools as they were, and
//! its children start with the same, as a spawn's do. A host may offer only
//! some of them ([`Settings::tools`](crate::Settings::tools)).

use std::collections::BTreeSet;
use std::str::FromStr;
use std::time::Duration;

use mensor_protocol::{CapabilityDecl, Name, OperationDecl};
use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::{Item, Offered, Switch, Tool};

/// The capability a hand declares when it can clone itself. The model never
/// sees it as a tool: the mind's own tools use it.
pub const CLONE: &str = "clone";

/// The most children one `fork` or `spawn` makes.
const MAX_CHILDREN: usize = 8;

/// The argument every hand tool takes.
pub(crate) const HAND: &str = "hand";

/// How many seconds a `wait` lasts when the model does not say.
const WAIT_SECONDS: u64 = 600;

/// The most seconds a `wait` lasts.
const MAX_WAIT_SECONDS: u64 = 3600;

/// One of the mind's own tools.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MindTool {
    /// `fork`: makes child minds that share the mind's history, each on a
    /// clone of a hand.
    Fork,
    /// `spawn`: makes child minds that start from only their prompt, each
    /// on a clone of a hand.
    Spawn,
    /// `clone_hand`: makes another hand of the mind from one of its own.
    CloneHand,
    /// `release_hand`: lets one of the mind's hands go.
    ReleaseHand,
    /// `tell`: says something to the mind's parent or a child.
    Tell,
    /// `wait`: waits for children to end their turns.
    Wait,
    /// `end`: ends one of the mind's children, and every mind it made.
    End,
    /// `background`: runs a hand tool without waiting for it, and wakes
    /// the mind when it ends.
    Background,
    /// `cancel`: stops a call `background` runs, and comes with it.
    Cancel,
}

/// A name that is not one of the mind's own tools.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error(
    "{0} is not one of a mind's own tools: fork, spawn, clone_hand, release_hand, tell, wait, end or background"
)]
pub struct NoMindTool(pub String);

impl MindTool {
    /// Every one, in the order they are shown.
    pub const ALL: [Self; 9] = [
        Self::Fork,
        Self::Spawn,
        Self::CloneHand,
        Self::ReleaseHand,
        Self::Tell,
        Self::Wait,
        Self::End,
        Self::Background,
        Self::Cancel,
    ];

    /// Those a host offers unless told otherwise: all but `background` and
    /// `cancel`. A mind that can fork or spawn can end what it made.
    pub const DEFAULT: [Self; 7] = [
        Self::Fork,
        Self::Spawn,
        Self::CloneHand,
        Self::ReleaseHand,
        Self::Tell,
        Self::Wait,
        Self::End,
    ];

    /// The tool whose offer offers this one: `background`'s for `cancel`.
    const fn offered_as(self) -> Self {
        match self {
            Self::Cancel => Self::Background,
            tool => tool,
        }
    }

    /// Whether it makes child minds: `fork` and `spawn` do.
    pub(crate) const fn makes_minds(self) -> bool {
        matches!(self, Self::Fork | Self::Spawn)
    }

    /// Its name, as the model is shown it.
    pub const fn name(self) -> &'static str {
        match self {
            Self::Fork => "fork",
            Self::Spawn => "spawn",
            Self::CloneHand => "clone_hand",
            Self::ReleaseHand => "release_hand",
            Self::Tell => "tell",
            Self::Wait => "wait",
            Self::End => "end",
            Self::Background => "background",
            Self::Cancel => "cancel",
        }
    }

    fn tool(self, models: &[Offered]) -> Tool {
        Tool {
            name: self.name().into(),
            description: self.description().into(),
            input: self.input(models),
        }
    }

    /// What the model is told it does.
    const fn description(self) -> &'static str {
        match self {
            Self::Fork => {
                "Fork into child minds that are copies of yourself and carry on as you would, \
                 one per prompt. Each child is given this conversation as it is now, a clone of \
                 one of your hands (a copy of it, its files included), and its own prompt, and \
                 then works on its own: this call only starts them. Each copy is in a directory \
                 of its own, which the result names: a child works there by relative paths, as a \
                 full path from this conversation still leads to the original. You are not told \
                 when children finish: call wait before you end your turn to read what they \
                 answer, and tell to say more to one."
            }
            Self::Spawn => {
                "Make new child minds, one per prompt, each with a role or task of its own that \
                 should not take on yours. Each child starts from only its prompt, none of this \
                 conversation, so its prompt must say all it needs. It is given a clone of one \
                 of your hands (a copy of it, its files included), and then works on its own: \
                 this call only starts them. Each copy is in a directory of its own: write paths \
                 in a prompt as relative ones, as a full path leads to the original. You are not \
                 told when children finish: call wait before you end your turn to read what they \
                 answer, and tell to say more to one. Spawned and forked children share one budget: a call that asks for \
                 more than is left is refused."
            }
            Self::CloneHand => {
                "Clone one of your hands. The clone is a copy of it, its files included, and \
                 joins you as another hand, so that you can work in both at once. It works in a \
                 directory of its own, which the result names: use relative paths there."
            }
            Self::ReleaseHand => {
                "Let one of your hands go. Its process ends, and it cannot be used again. A \
                 clone's copy is deleted, with any change in it you have not brought back first."
            }
            Self::Tell => {
                "Send a message to your parent or to one of your children. It reaches that mind \
                 as a prompt, marked as yours. This does not wait for an answer."
            }
            Self::Wait => {
                "Wait until children have ended their turns, and read what each said last. \
                 Once its seconds have passed, a child still going is reported as working, or \
                 as hands_away with the names of its own hands that are not connected: those \
                 are the child's copies, not your hands, and only whoever runs them can bring \
                 them back. It ends early when your parent or a child sends you a message. Wait \
                 again to wait longer."
            }
            Self::End => {
                "End one of your children, once its work is done or no longer needed, and \
                 every mind it forked or spawned: each stops at once and lets its hands go, \
                 and their copies are deleted, with any change in them you have not brought \
                 back first. It cannot be undone."
            }
            Self::Background => {
                "Run one of your hand tools in the background, and go on without its result: \
                 only for calls that wait for something; set the tool's own timeout (bash: \
                 timeoutMs); that hand runs nothing else until it returns. You are told how \
                 it ended, even once your turn has ended. Use cancel to stop it."
            }
            Self::Cancel => {
                "Stop a call you ran in the background. Its hand is free from your next step on."
            }
        }
    }

    /// The input it takes, as a JSON Schema, on a host that offers `models`.
    fn input(self, models: &[Offered]) -> Value {
        match self {
            Self::Fork | Self::Spawn => json!({
                "type": "object",
                "properties": {
                    "hand": {"type": "string", "description":
                        "The hand to clone for each child. You may leave it out when only one of your hands can be cloned."},
                    "prompts": {"type": "array", "items": self.child(models),
                        "minItems": 1, "maxItems": MAX_CHILDREN,
                        "description": "One prompt per child: what that child is to do."},
                },
                "required": ["prompts"],
            }),
            Self::CloneHand => json!({
                "type": "object",
                "properties": {
                    "hand": {"type": "string", "description":
                        "The hand to clone. You may leave it out when only one of your hands can be cloned."},
                    "name": {"type": "string", "description":
                        "A name for the clone. One is chosen when you leave it out."},
                },
            }),
            Self::ReleaseHand => json!({
                "type": "object",
                "properties": {
                    "hand": {"type": "string", "description": "The hand to let go."},
                },
                "required": ["hand"],
            }),
            Self::Tell => json!({
                "type": "object",
                "properties": {
                    "mind": {"type": "string", "description": "Your parent's name or a child's."},
                    "text": {"type": "string", "description": "The message."},
                },
                "required": ["mind", "text"],
            }),
            Self::Wait => json!({
                "type": "object",
                "properties": {
                    "minds": {"type": "array", "items": {"type": "string"}, "description":
                        "The children to wait for. Leave it out to wait for all of them."},
                    "seconds": {"type": "integer", "minimum": 1, "maximum": MAX_WAIT_SECONDS,
                        "description": format!("The most seconds to wait: {WAIT_SECONDS} when you leave it out.")},
                },
            }),
            Self::End => json!({
                "type": "object",
                "properties": {
                    "mind": {"type": "string", "description": "The child's name."},
                },
                "required": ["mind"],
            }),
            Self::Background => json!({
                "type": "object",
                "properties": {
                    "tool": {"type": "string", "description": "The hand tool to run, by name."},
                    "input": {"type": "object", "description": "Its input, as that tool takes it: an object."},
                    "hand": {"type": "string", "description":
                        "Which of your hands runs it. You may leave it out when only one of your hands can."},
                },
                "required": ["tool"],
            }),
            Self::Cancel => json!({
                "type": "object",
                "properties": {"call": {"type": "integer", "description":
                    "The call to stop, by the number background gave it."}},
                "required": ["call"],
            }),
        }
    }

    /// What `prompts` takes for each child: its prompt alone, or with the
    /// model it asks where `models` leave a choice.
    fn child(self, models: &[Offered]) -> Value {
        let [first, _, ..] = models else {
            return json!({"type": "string"});
        };
        let names: Vec<&str> = models.iter().map(|model| model.name.as_str()).collect();
        let model = if self == Self::Fork {
            "The model this child asks. Leave it out to keep yours: any other rereads this whole \
             conversation at full price."
        } else {
            "The model this child asks: yours when you leave it out. It starts empty, so any \
             other rereads nothing."
        };
        let mut effort = json!({"type": "string", "description":
            "How hard it works, such as low or high. Say its model too. That model's default \
             when you leave it out."});
        if let Some(taken) = first.efforts
            && models.iter().all(|model| model.efforts == Some(taken))
        {
            effort["enum"] = json!(taken);
        }
        json!({
            "type": "object",
            "properties": {
                "prompt": {"type": "string"},
                "model": {"type": "string", "enum": names, "description": model},
                "effort": effort,
            },
            "required": ["prompt"],
        })
    }
}

impl FromStr for MindTool {
    type Err = NoMindTool;

    /// A tool a host may be told to offer, by name: `cancel` comes with
    /// `background`.
    fn from_str(name: &str) -> Result<Self, NoMindTool> {
        Self::ALL
            .into_iter()
            .filter(|tool| tool.offered_as() == *tool)
            .find(|tool| tool.name() == name)
            .ok_or_else(|| NoMindTool(name.to_owned()))
    }
}

/// A child a `fork` or a `spawn` asks for.
#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Child {
    /// What it is to do.
    pub(crate) prompt: String,
    /// The model it asks, when it is not to keep its parent's.
    pub(crate) model: Option<String>,
    /// How hard that model works.
    pub(crate) effort: Option<String>,
}

impl Child {
    /// What has it ask the model it was given, if it was given one.
    pub(crate) fn switched(&self) -> Option<Item> {
        let (model, effort) = (self.model.clone()?, self.effort.clone());
        Some(Item::Switched(Switch { model, effort }))
    }
}

/// The children a `fork` or a `spawn` given `input` asks for, each by its
/// prompt alone or as an object, if that is what it holds. It reads the
/// input alone, so that a use means the same whenever it is read again.
pub(crate) fn children(input: &Value) -> Option<Vec<Child>> {
    let given = input["prompts"].as_array().map_or(&[][..], Vec::as_slice);
    let children: Option<Vec<Child>> = given
        .iter()
        .map(|given| match given {
            Value::String(prompt) => Some(Child {
                prompt: prompt.clone(),
                ..Child::default()
            }),
            Value::Object(_) => Child::deserialize(given).ok(),
            // Serde would read a struct from an array too.
            _ => None,
        })
        .collect();
    children.filter(|children| (1..=MAX_CHILDREN).contains(&children.len()))
}

/// What `prompts` are, for a model that gave something else, in the one
/// shape it is shown on a host that offers `models`.
pub(crate) fn prompts_are(models: &[Offered]) -> String {
    if models.len() < 2 {
        return format!("prompts are 1 to {MAX_CHILDREN} strings, one per child");
    }
    format!(
        "prompts are 1 to {MAX_CHILDREN} objects, one per child: its prompt, and its model and \
         effort if you choose them, go inside its object, and no other key does"
    )
}

/// How long a `wait` given `input` lasts.
pub(crate) fn wait_time(input: &Value) -> Result<Duration, String> {
    let seconds = match &input["seconds"] {
        Value::Null => Some(WAIT_SECONDS),
        seconds => seconds
            .as_u64()
            .filter(|seconds| (1..=MAX_WAIT_SECONDS).contains(seconds)),
    };
    let seconds =
        seconds.ok_or_else(|| format!("seconds is a whole number from 1 to {MAX_WAIT_SECONDS}"))?;
    Ok(Duration::from_secs(seconds))
}

/// What a tool does.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Does {
    /// An operation of a hand's capability.
    Hand {
        capability: String,
        operation: String,
    },
    /// One of the mind's own.
    Mind(MindTool),
}

/// The tools of a mind's hands, and its own.
#[derive(Clone, Debug, Default)]
pub(crate) struct Table {
    /// Each tool, what it does, and the hands that can do it.
    entries: Vec<(Tool, Does, Vec<Name>)>,
}

impl Table {
    /// The tools of `hands`, the mind's hands that are not released, in the
    /// order of their names, then those of the mind's own that are
    /// `offered`. An operation two hands declare is one tool, defined as the
    /// first of them declares it. `fork` and `spawn` take a model for each
    /// child when the host's `models` are more than one.
    ///
    /// `tell` and `wait` are shown while a hand can be cloned or the mind
    /// has a `parent` or `children`, `end` while a hand can be cloned or it
    /// has `children`, and the others while a hand can be cloned: so a fork
    /// leaves the mind's tools as they were, and its children start with
    /// the same, and a prompt's cache, and the reasoning bound to it, hold
    /// across it.
    pub(crate) fn new<'a>(
        hands: impl IntoIterator<Item = (&'a Name, &'a [CapabilityDecl])>,
        parent: bool,
        children: bool,
        offered: &[MindTool],
        models: &[Offered],
    ) -> Self {
        let mut operations: Vec<(&str, &OperationDecl, Vec<Name>)> = Vec::new();
        let mut cloners = Vec::new();
        for (hand, capabilities) in hands {
            for capability in capabilities {
                if capability.name == CLONE {
                    cloners.push(hand.clone());
                    continue;
                }
                for operation in &capability.operations {
                    let known = operations.iter_mut().find(|(of, declared, _)| {
                        *of == capability.name && declared.name == operation.name
                    });
                    match known {
                        Some((_, _, holders)) => holders.push(hand.clone()),
                        None => operations.push((&capability.name, operation, vec![hand.clone()])),
                    }
                }
            }
        }

        let names = tool_names(
            &operations
                .iter()
                .map(|(capability, operation, _)| (*capability, operation.name.as_str()))
                .collect::<Vec<_>>(),
        );
        let mut entries: Vec<_> = operations
            .iter()
            .zip(names)
            .map(|((capability, operation, holders), name)| {
                let tool = Tool {
                    name,
                    description: operation.description.clone(),
                    input: with_hand(&operation.input),
                };
                let does = Does::Hand {
                    capability: (*capability).to_owned(),
                    operation: operation.name.clone(),
                };
                (tool, does, holders.clone())
            })
            .collect();
        for tool in MindTool::ALL {
            let shown = match tool {
                MindTool::Fork | MindTool::Spawn | MindTool::CloneHand | MindTool::ReleaseHand => {
                    !cloners.is_empty()
                }
                MindTool::Tell | MindTool::Wait => parent || children || !cloners.is_empty(),
                MindTool::End => children || !cloners.is_empty(),
                MindTool::Background | MindTool::Cancel => !operations.is_empty(),
            };
            if !shown || !offered.contains(&tool.offered_as()) {
                continue;
            }
            let holders = match tool {
                MindTool::Tell
                | MindTool::Wait
                | MindTool::End
                | MindTool::Background
                | MindTool::Cancel => Vec::new(),
                MindTool::Fork | MindTool::Spawn | MindTool::CloneHand | MindTool::ReleaseHand => {
                    cloners.clone()
                }
            };
            entries.push((tool.tool(models), Does::Mind(tool), holders));
        }
        Self { entries }
    }

    /// The name the model is shown for `operation` of `capability`, if a
    /// hand of the table declares it.
    pub(crate) fn name_of(&self, capability: &str, operation: &str) -> Option<&str> {
        self.entries
            .iter()
            .find(|entry| operation_of(entry) == Some((capability, operation)))
            .map(|(tool, ..)| tool.name.as_str())
    }

    /// The tools, as the model is shown them.
    pub(crate) fn tools(&self) -> Vec<Tool> {
        self.entries.iter().map(|(tool, ..)| tool.clone()).collect()
    }

    /// What the tool named `name` does, and the hands that can do it: for
    /// the mind's own tools, the hands that can be cloned, and none for
    /// `tell`, `wait` and `end`.
    ///
    /// A hand tool is also found by the name it had before hands came or
    /// went: its operation alone, when one operation has it, or
    /// `<capability>_<operation>`.
    pub(crate) fn find(&self, name: &str) -> Option<(&Does, &[Name])> {
        match self.find_all(name).as_slice() {
            [only] => Some(*only),
            _ => None,
        }
    }

    /// The tools `name` may mean, by the names they have now, each with
    /// the hands that can do it.
    pub(crate) fn named(&self, name: &str) -> Vec<(&str, &[Name])> {
        let found = self.find_all(name);
        self.entries
            .iter()
            .filter(|(_, does, _)| found.iter().any(|(of, _)| std::ptr::eq(*of, does)))
            .map(|(tool, _, holders)| (tool.name.as_str(), holders.as_slice()))
            .collect()
    }

    /// Every tool `name` may mean: the one so named, or else each hand
    /// tool it named before hands came or went, by its operation alone or
    /// as `<capability>_<operation>`.
    pub(crate) fn find_all(&self, name: &str) -> Vec<(&Does, &[Name])> {
        // No two tools have one name (`tool_names`).
        if let Some(exact) = self.entries.iter().find(|(tool, ..)| tool.name == name) {
            return vec![found(exact)];
        }
        self.formerly(name).into_iter().map(found).collect()
    }

    /// The names `hand`'s tools that `name` named before hands came or
    /// went have now.
    pub(crate) fn renamed(&self, name: &str, hand: &Name) -> Vec<&str> {
        self.formerly(name)
            .into_iter()
            .filter(|(_, _, holders)| holders.contains(hand))
            .map(|(tool, ..)| tool.name.as_str())
            .collect()
    }

    /// Each hand tool `name` named before hands came or went, by its
    /// operation alone or as `<capability>_<operation>`.
    fn formerly(&self, name: &str) -> Vec<&(Tool, Does, Vec<Name>)> {
        self.entries
            .iter()
            .filter(|entry| {
                operation_of(entry).is_some_and(|(capability, operation)| {
                    operation == name
                        || name
                            .strip_prefix(capability)
                            .and_then(|rest| rest.strip_prefix('_'))
                            == Some(operation)
                })
            })
            .collect()
    }
}

/// The name each of `operations`, given as capability and operation, is
/// shown by: its operation alone, or `<capability>_<operation>` when another
/// operation or one of the mind's own tools has that name. When that still
/// gives two the same name, one qualified only because a mind tool has its
/// operation's name gives way to every other, so a mind tool added in a
/// later version never hands a name the model was shown to another
/// operation. Next a qualified name keeps it over an operation alone, and
/// of two qualified ones the first by capability and operation keeps it.
/// The other takes `<capability>_<operation>`, or that with the lowest
/// number from 2 that is free. So no two tools share a name, a name changes
/// only where two met, and names depend on the operations offered, never on
/// which hands offer them.
fn tool_names(operations: &[(&str, &str)]) -> Vec<String> {
    let reserved = |name: &str| MindTool::ALL.iter().any(|tool| tool.name() == name);
    let shared = |name: &str| {
        operations
            .iter()
            .filter(|(_, operation)| *operation == name)
            .count()
            > 1
            || reserved(name)
    };
    let qualified = |(capability, operation): (&str, &str)| format!("{capability}_{operation}");
    let mut names: Vec<String> = operations
        .iter()
        .map(|&(capability, operation)| {
            if shared(operation) {
                qualified((capability, operation))
            } else {
                operation.to_owned()
            }
        })
        .collect();
    let mut order: Vec<usize> = (0..operations.len()).collect();
    order.sort_by_key(|&at| {
        let operation = operations[at].1;
        (reserved(operation), !shared(operation), operations[at])
    });
    let mut taken: BTreeSet<String> = MindTool::ALL
        .iter()
        .map(|tool| tool.name().to_owned())
        .collect();
    let lost: Vec<usize> = order
        .into_iter()
        .filter(|&at| !taken.insert(names[at].clone()))
        .collect();
    for at in lost {
        let name = qualified(operations[at]);
        let mut free = name.clone();
        let mut number = 1;
        while taken.contains(&free) {
            number += 1;
            free = format!("{name}_{number}");
        }
        taken.insert(free.clone());
        names[at] = free;
    }
    names
}

/// What an entry does, and the hands that can do it.
fn found((_, does, holders): &(Tool, Does, Vec<Name>)) -> (&Does, &[Name]) {
    (does, holders.as_slice())
}

/// The capability and operation of a hand tool's entry.
fn operation_of(entry: &(Tool, Does, Vec<Name>)) -> Option<(&str, &str)> {
    match &entry.1 {
        Does::Hand {
            capability,
            operation,
        } => Some((capability, operation)),
        Does::Mind(_) => None,
    }
}

/// `schema` with a `hand` property that names the hand to run it.
fn with_hand(schema: &Value) -> Value {
    let mut schema = schema.clone();
    if let Value::Object(object) = &mut schema {
        let properties = object
            .entry("properties")
            .or_insert_with(|| Value::Object(Map::new()));
        if let Value::Object(properties) = properties {
            properties.insert(
                HAND.into(),
                json!({"type": "string", "description":
                    "Which of your hands runs this. You may leave it out when only one of your hands can do this."}),
            );
        }
    }
    schema
}

/// The hand a tool use names, if it names one, and the rest of its input.
/// A `hand` that is not a valid name is given back as an error to tell the
/// model.
pub(crate) fn split(input: &Value) -> (Option<Result<Name, String>>, Value) {
    let Value::Object(object) = input else {
        return (None, input.clone());
    };
    let mut rest = object.clone();
    let hand = rest.remove(HAND).map(|hand| match hand {
        Value::String(hand) => Name::new(hand.as_str()).map_err(|_| hand),
        other => Err(other.to_string()),
    });
    (hand, Value::Object(rest))
}

/// A hand's operations, each by its capability and its own name, and
/// whether it can be cloned.
pub(crate) fn abilities(capabilities: &[CapabilityDecl]) -> (Vec<(&str, &str)>, bool) {
    let operations = capabilities
        .iter()
        .filter(|capability| capability.name != CLONE)
        .flat_map(|capability| {
            capability
                .operations
                .iter()
                .map(|operation| (capability.name.as_str(), operation.name.as_str()))
        })
        .collect();
    let clones = capabilities
        .iter()
        .any(|capability| capability.name == CLONE);
    (operations, clones)
}

#[cfg(test)]
mod tests {
    use mensor_protocol::OperationDecl;
    use proptest::prelude::*;
    use proptest::test_runner::{Config, RngSeed};

    use super::*;

    fn capability(name: &str, operations: &[&str]) -> CapabilityDecl {
        CapabilityDecl {
            name: name.into(),
            operations: operations
                .iter()
                .map(|operation| OperationDecl {
                    name: (*operation).into(),
                    description: format!("{name} {operation}"),
                    input: json!({"type": "object", "properties": {"x": {"type": "string"}}}),
                })
                .collect(),
        }
    }

    fn name(name: &str) -> Name {
        Name::new(name).unwrap()
    }

    fn names(table: &Table) -> Vec<String> {
        table.tools().into_iter().map(|tool| tool.name).collect()
    }

    #[test]
    fn a_tool_is_named_after_its_operation_and_takes_a_hand() {
        let a1 = vec![
            capability("commands", &["bash"]),
            capability("files", &["read"]),
        ];
        let table = Table::new([(&name("a1"), a1.as_slice())], false, false, &[], &[]);
        assert_eq!(names(&table), ["bash", "read"]);
        let read = &table.tools()[1];
        assert!(read.input["properties"]["x"].is_object());
        assert_eq!(read.input["properties"]["hand"]["type"], "string");
        let (does, holders) = table.find("read").unwrap();
        assert_eq!(
            does,
            &Does::Hand {
                capability: "files".into(),
                operation: "read".into()
            }
        );
        assert_eq!(holders, [name("a1")]);
    }

    #[test]
    fn operations_that_share_a_name_carry_their_capability() {
        let a1 = vec![
            capability("files", &["read", "write"]),
            capability("notes", &["read"]),
        ];
        let table = Table::new([(&name("a1"), a1.as_slice())], false, false, &[], &[]);
        assert_eq!(names(&table), ["files_read", "write", "notes_read"]);
    }

    #[test]
    fn hands_with_one_operation_share_one_tool() {
        let a1 = vec![capability("commands", &["bash"])];
        let b2 = vec![
            capability("commands", &["bash"]),
            capability("fetch", &["fetch"]),
        ];
        let table = Table::new(
            [(&name("a1"), a1.as_slice()), (&name("b2"), b2.as_slice())],
            false,
            false,
            &[],
            &[],
        );
        assert_eq!(names(&table), ["bash", "fetch"]);
        assert_eq!(table.find("bash").unwrap().1, [name("a1"), name("b2")]);
        assert_eq!(table.find("fetch").unwrap().1, [name("b2")]);
    }

    #[test]
    fn each_of_the_minds_own_tools_is_shown_while_it_applies() {
        let plain = vec![capability("commands", &["bash"])];
        let hands = [(&name("a1"), plain.as_slice())];
        assert_eq!(
            names(&Table::new(hands, false, false, &MindTool::ALL, &[])),
            ["bash", "background", "cancel"]
        );
        assert_eq!(
            names(&Table::new(hands, true, false, &MindTool::ALL, &[])),
            ["bash", "tell", "wait", "background", "cancel"]
        );
        assert_eq!(
            names(&Table::new(hands, false, true, &MindTool::ALL, &[])),
            ["bash", "tell", "wait", "end", "background", "cancel"]
        );

        let cloning = vec![
            capability("commands", &["bash"]),
            capability(CLONE, &["clone"]),
        ];
        let fork = vec![capability("tools", &["fork"])];
        let table = Table::new(
            [
                (&name("a1"), cloning.as_slice()),
                (&name("b2"), plain.as_slice()),
                (&name("c3"), fork.as_slice()),
            ],
            false,
            false,
            &MindTool::ALL,
            &[],
        );
        assert_eq!(
            names(&table),
            [
                "bash",
                "tools_fork",
                "fork",
                "spawn",
                "clone_hand",
                "release_hand",
                "tell",
                "wait",
                "end",
                "background",
                "cancel"
            ]
        );
        let (does, cloners) = table.find("fork").unwrap();
        assert_eq!(does, &Does::Mind(MindTool::Fork));
        assert_eq!(cloners, [name("a1")]);
        let (does, cloners) = table.find("spawn").unwrap();
        assert_eq!(does, &Does::Mind(MindTool::Spawn));
        assert_eq!(cloners, [name("a1")]);
    }

    #[test]
    fn a_host_offers_only_the_minds_own_tools_it_chooses() {
        let cloning = vec![capability(CLONE, &["clone"])];
        let hands = [(&name("a1"), cloning.as_slice())];
        let table = Table::new(hands, false, false, &[MindTool::Fork, MindTool::Wait], &[]);
        assert_eq!(names(&table), ["fork", "wait"]);
        assert!(table.find("clone_hand").is_none());
        assert!(table.find("release_hand").is_none());
        assert_eq!(table.find("fork").unwrap().1, [name("a1")]);
        assert!(Table::new(hands, false, false, &[], &[]).tools().is_empty());
    }

    #[test]
    fn cancel_comes_with_background_and_is_never_offered_alone() {
        let plain = vec![capability("commands", &["bash"])];
        let hands = [(&name("a1"), plain.as_slice())];
        let offered = |tools: &[MindTool]| names(&Table::new(hands, false, false, tools, &[]));
        assert_eq!(
            offered(&[MindTool::Background]),
            ["bash", "background", "cancel"]
        );
        assert_eq!(offered(&[MindTool::Cancel]), ["bash"]);
        assert_eq!(
            "cancel".parse::<MindTool>(),
            Err(NoMindTool("cancel".into()))
        );
    }

    #[test]
    fn a_tool_use_names_its_hand_apart_from_its_input() {
        let (hand, rest) = split(&json!({"hand": "b2", "command": "ls"}));
        assert_eq!(hand, Some(Ok(name("b2"))));
        assert_eq!(rest, json!({"command": "ls"}));
        assert_eq!(split(&json!({"command": "ls"})).0, None);
        assert_eq!(split(&json!({"hand": 7})).0, Some(Err("7".into())));
    }

    /// The seed every property here starts from, unless `PROPTEST_RNG_SEED`
    /// says another: the same as the mind's tests'.
    const PROPERTY_SEED: u64 = 0x6d65_6e73_6f72;

    /// Properties run 256 cases from [`PROPERTY_SEED`], the same each run,
    /// unless `PROPTEST_CASES` or `PROPTEST_RNG_SEED` say otherwise.
    fn config() -> Config {
        let mut config = Config {
            failure_persistence: None,
            ..Config::default()
        };
        if std::env::var_os("PROPTEST_CASES").is_none() {
            config.cases = 256;
        }
        if std::env::var_os("PROPTEST_RNG_SEED").is_none() {
            config.rng_seed = RngSeed::Fixed(PROPERTY_SEED);
        }
        config
    }

    /// Names that meet once qualified, numbered, or as a mind tool's.
    const CAPABILITIES: [&str; 7] = ["a", "a_b", "b", "jobs", "other", "release", "x"];
    const OPERATIONS: [&str; 15] = [
        "b",
        "b_c",
        "c",
        "a_b_c",
        "a_b_c_2",
        "fork",
        "jobs_fork",
        "jobs_fork_2",
        "other_jobs_fork",
        "hand",
        "release_hand",
        "wait",
        "end",
        "jobs_end",
        "spawn",
    ];

    /// What a hand can do: some of those operations, and perhaps clone.
    fn any_hand() -> impl Strategy<Value = Vec<CapabilityDecl>> {
        let pairs = (0..CAPABILITIES.len(), 0..OPERATIONS.len());
        (proptest::collection::btree_set(pairs, 0..12), any::<bool>()).prop_map(
            |(pairs, clones)| {
                let mut capabilities: Vec<CapabilityDecl> = CAPABILITIES
                    .iter()
                    .enumerate()
                    .map(|(at, name)| {
                        let operations: Vec<&str> = pairs
                            .iter()
                            .filter(|(of, _)| *of == at)
                            .map(|(_, operation)| OPERATIONS[*operation])
                            .collect();
                        capability(name, &operations)
                    })
                    .filter(|capability| !capability.operations.is_empty())
                    .collect();
                if clones {
                    capabilities.push(capability(CLONE, &[CLONE]));
                }
                capabilities
            },
        )
    }

    proptest! {
        #![proptest_config(config())]

        #[test]
        fn whatever_hands_offer_each_tool_has_a_name_of_its_own_that_finds_it(
            hands in proptest::collection::vec(any_hand(), 1..4),
        ) {
            let named: Vec<Name> = (1..=hands.len()).map(|n| name(&format!("h{n}"))).collect();
            let table = Table::new(
                named.iter().zip(&hands).map(|(hand, can)| (hand, can.as_slice())),
                true,
                true,
                &MindTool::ALL,
                &[],
            );
            let shown = names(&table);
            let unique: BTreeSet<&String> = shown.iter().collect();
            prop_assert_eq!(unique.len(), shown.len(), "{:?}", shown);
            for (tool, does, _) in &table.entries {
                let found = table.find(&tool.name).map(|(found, _)| found);
                prop_assert_eq!(found, Some(does), "{}", tool.name);
            }
        }
    }
}
