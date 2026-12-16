//! A page's accessibility tree as the caller reads it: one line a node,
//! indented by depth, each element it can act on marked with a ref.
//!
//! ```text
//! - heading "Find a fruit" level=1
//! - form
//!   - textbox "Fruit" [r3]
//!   - button "Search" [r15]
//! - list
//!   - listitem: Apple
//! ```
//!
//! A ref is `r` and the node's `backendDOMNodeId`, which stays the same for
//! as long as the element does, so a ref from an earlier snapshot of the
//! same page still works.

use std::collections::{HashMap, HashSet};
use std::fmt::Write;

use serde::Deserialize;
use serde_json::Value;

/// One node of `Accessibility.getFullAXTree`.
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AxNode {
    pub(crate) node_id: String,
    #[serde(default)]
    pub(crate) ignored: bool,
    pub(crate) role: Option<AxValue>,
    pub(crate) name: Option<AxValue>,
    pub(crate) value: Option<AxValue>,
    #[serde(default)]
    pub(crate) properties: Vec<AxProperty>,
    #[serde(default)]
    pub(crate) child_ids: Vec<String>,
    pub(crate) parent_id: Option<String>,
    #[serde(rename = "backendDOMNodeId")]
    pub(crate) backend_dom_node_id: Option<i64>,
}

#[derive(Clone, Debug, Deserialize)]
pub(crate) struct AxValue {
    pub(crate) value: Option<Value>,
}

#[derive(Clone, Debug, Deserialize)]
pub(crate) struct AxProperty {
    pub(crate) name: String,
    pub(crate) value: AxValue,
}

/// How much of a snapshot one call shows.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Limits {
    pub(crate) refs: usize,
    pub(crate) bytes: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            refs: 400,
            bytes: 24 * 1024,
        }
    }
}

/// A page's tree, rendered.
#[derive(Debug)]
pub(crate) struct Snapshot {
    /// The lines shown, and a note of any left out.
    pub(crate) text: String,
    /// Every ref in the whole tree, shown or not.
    pub(crate) refs: HashSet<i64>,
    /// Every line, uncut, to look for text in.
    pub(crate) whole: String,
    /// How many lines the whole page has, and how many are shown.
    pub(crate) lines: usize,
    pub(crate) shown: usize,
}

/// Nodes left out with everything under them.
const DROPPED: &[&str] = &["InlineTextBox", "ListMarker", "LineBreak"];

/// Nodes with no name that are not shown themselves: their children take
/// their place.
const PLAIN: &[&str] = &[
    "RootWebArea",
    "generic",
    "none",
    "presentation",
    "LabelText",
    "paragraph",
    "Section",
    "group",
    "GenericContainer",
    "Div",
    "Pre",
    "LayoutTable",
    "LayoutTableRow",
    "LayoutTableCell",
    "sectionheader",
    "sectionfooter",
];

/// Roles the caller can act on, whether or not they can take focus.
const ACTIVE: &[&str] = &[
    "button",
    "link",
    "textbox",
    "searchbox",
    "combobox",
    "checkbox",
    "radio",
    "switch",
    "slider",
    "spinbutton",
    "menuitem",
    "menuitemcheckbox",
    "menuitemradio",
    "tab",
    "option",
    "listbox",
    "treeitem",
    "textField",
    "TextField",
];

/// How deep the tree is followed. A page deeper than this is shown to here.
const MAX_DEPTH: usize = 256;

struct Line {
    depth: usize,
    text: String,
    has_ref: bool,
}

/// Renders `nodes`, starting at line `from` of the whole rendering.
pub(crate) fn render(nodes: &[AxNode], from: usize, limits: Limits) -> Snapshot {
    let by_id: HashMap<&str, &AxNode> = nodes.iter().map(|n| (n.node_id.as_str(), n)).collect();
    let mut walk = Walk {
        by_id: &by_id,
        lines: Vec::new(),
        refs: HashSet::new(),
    };
    if let Some(root) = nodes
        .iter()
        .find(|n| n.parent_id.is_none())
        .or_else(|| nodes.first())
    {
        walk.node(root, 0, "", 0);
    }

    let total = walk.lines.len();
    let mut text = String::new();
    if from > 0 {
        let _ = writeln!(
            text,
            "... {} lines above: snapshot from 0 for them",
            from.min(total)
        );
    }
    let mut refs = 0;
    let mut end = from.min(total);
    for line in walk.lines.iter().skip(from) {
        let width = line.depth * 2 + line.text.len() + 1;
        if text.len() + width > limits.bytes || (line.has_ref && refs == limits.refs) {
            break;
        }
        refs += usize::from(line.has_ref);
        for _ in 0..line.depth {
            text.push_str("  ");
        }
        text.push_str(&line.text);
        text.push('\n');
        end += 1;
    }
    if end < total {
        let _ = writeln!(
            text,
            "... {} more lines: snapshot with from={end} for the rest",
            total - end
        );
    }
    if total == 0 {
        text.push_str("(the page has nothing to show)\n");
    }
    let mut whole = String::new();
    for line in &walk.lines {
        whole.push_str(&line.text);
        whole.push('\n');
    }
    Snapshot {
        text,
        refs: walk.refs,
        whole,
        lines: total,
        shown: end - from.min(total),
    }
}

struct Walk<'a> {
    by_id: &'a HashMap<&'a str, &'a AxNode>,
    lines: Vec<Line>,
    refs: HashSet<i64>,
}

impl Walk<'_> {
    /// Adds the lines of `node` and its children at `depth`. `above` is the
    /// name of the nearest node shown above it.
    fn node(&mut self, node: &AxNode, depth: usize, above: &str, level: usize) {
        if level > MAX_DEPTH {
            return;
        }
        let role = text_of(node.role.as_ref());
        if DROPPED.contains(&role.as_str()) {
            return;
        }
        let name = clean(&text_of(node.name.as_ref()), 200);
        // The page itself is not a line: its title heads the result.
        if node.ignored
            || role == "RootWebArea"
            || (name.is_empty() && PLAIN.contains(&role.as_str()))
        {
            self.children(node, depth, above, level);
            return;
        }
        if role == "StaticText" {
            if !name.is_empty() && name != above {
                self.lines.push(Line {
                    depth,
                    text: format!("- text: {}", clean(&text_of(node.name.as_ref()), 300)),
                    has_ref: false,
                });
            }
            return;
        }

        let mut line = format!("- {role}");
        if !name.is_empty() {
            let _ = write!(line, " \"{}\"", name.replace('"', "\\\""));
        }
        let value = clean(&text_of(node.value.as_ref()), 200);
        if !value.is_empty() && value != name {
            let _ = write!(line, " value=\"{}\"", value.replace('"', "\\\""));
        }
        for state in states(node) {
            line.push(' ');
            line.push_str(&state);
        }
        let active = ACTIVE.contains(&role.as_str()) || flag(node, "focusable");
        let id = node.backend_dom_node_id.filter(|_| active);
        if let Some(id) = id {
            self.refs.insert(id);
            let _ = write!(line, " [r{id}]");
        }
        if role == "link"
            && let Some(url) = property(node, "url").and_then(Value::as_str)
        {
            let _ = write!(line, " -> {}", clean(url, 120));
        }

        let at = self.lines.len();
        self.lines.push(Line {
            depth,
            text: line,
            has_ref: id.is_some(),
        });
        self.children(node, depth + 1, &name, level);
        // A node with no name and one line of text under it reads better as
        // one line: `- listitem: Apple`.
        if name.is_empty() && self.lines.len() == at + 2 {
            let child = &self.lines[at + 1];
            if child.depth == depth + 1
                && let Some(text) = child.text.strip_prefix("- text: ")
            {
                let merged = format!("{}: {text}", self.lines[at].text);
                self.lines.truncate(at + 1);
                self.lines[at].text = merged;
            }
        }
    }

    fn children(&mut self, node: &AxNode, depth: usize, above: &str, level: usize) {
        for id in &node.child_ids {
            if let Some(child) = self.by_id.get(id.as_str()) {
                self.node(child, depth, above, level + 1);
            }
        }
    }
}

/// The states worth saying of a node, such as `checked` or `level=2`.
fn states(node: &AxNode) -> Vec<String> {
    let mut states = Vec::new();
    for property in &node.properties {
        let value = property.value.value.as_ref();
        let on = matches!(value, Some(Value::Bool(true)))
            || matches!(value, Some(Value::String(s)) if s == "true");
        match property.name.as_str() {
            "level" => {
                if let Some(level) = value.and_then(Value::as_u64)
                    && text_of(node.role.as_ref()) == "heading"
                {
                    states.push(format!("level={level}"));
                }
            }
            "checked" | "pressed" => {
                if on {
                    states.push(property.name.clone());
                } else if matches!(value, Some(Value::String(s)) if s == "mixed") {
                    states.push("mixed".into());
                }
            }
            "expanded" => states.push(if on { "expanded" } else { "collapsed" }.into()),
            "disabled" | "selected" | "focused" | "required" | "readonly" if on => {
                states.push(property.name.clone());
            }
            _ => {}
        }
    }
    states
}

fn property<'a>(node: &'a AxNode, name: &str) -> Option<&'a Value> {
    node.properties
        .iter()
        .find(|p| p.name == name)
        .and_then(|p| p.value.value.as_ref())
}

fn flag(node: &AxNode, name: &str) -> bool {
    matches!(property(node, name), Some(Value::Bool(true)))
}

fn text_of(value: Option<&AxValue>) -> String {
    match value.and_then(|v| v.value.as_ref()) {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Number(number)) => number.to_string(),
        Some(Value::Bool(b)) => b.to_string(),
        _ => String::new(),
    }
}

/// `text` on one line, its runs of whitespace made one space, and cut to
/// `max` characters.
fn clean(text: &str, max: usize) -> String {
    let mut out = String::new();
    for (count, word) in text.split_whitespace().enumerate() {
        if count > 0 {
            out.push(' ');
        }
        out.push_str(word);
    }
    if out.chars().count() > max {
        out = out.chars().take(max).collect::<String>() + "…";
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> Vec<AxNode> {
        #[derive(Deserialize)]
        struct Tree {
            nodes: Vec<AxNode>,
        }
        let tree: Tree = serde_json::from_str(include_str!("../tests/fixtures/form.json")).unwrap();
        tree.nodes
    }

    #[test]
    fn a_recorded_page_reads_as_lines_with_refs() {
        let snapshot = render(&fixture(), 0, Limits::default());
        let goldens = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/goldens");
        harness_kit::golden::check(&goldens, "form.snapshot", &snapshot.text).unwrap();
        assert_eq!(
            snapshot.text,
            "- heading \"Find a fruit\" level=1\n\
             - text: Type a fruit and press Search.\n\
             - form\n\
             \x20 - text: Fruit\n\
             \x20 - textbox \"Fruit\" [r3]\n\
             \x20 - button \"Search\" [r15]\n\
             - navigation\n\
             \x20 - link \"About this page\" [r18] -> http://127.0.0.1:8765/about\n\
             - list\n\
             \x20 - listitem: Apple\n\
             \x20 - listitem: Pear\n\
             - checkbox \"Ripe only\" checked [r4]\n"
        );
        assert_eq!(snapshot.refs, HashSet::from([3, 15, 18, 4]));
    }

    #[test]
    fn a_long_page_is_cut_and_can_be_read_from_where_it_was_cut() {
        let nodes = fixture();
        let cut = render(
            &nodes,
            0,
            Limits {
                refs: 2,
                bytes: 4096,
            },
        );
        assert!(
            cut.text
                .ends_with("... 5 more lines: snapshot with from=7 for the rest\n")
        );
        assert!(cut.text.contains("[r15]") && !cut.text.contains("[r18]"));
        // Every ref of the page is known, shown or not.
        assert!(cut.refs.contains(&18));
        let rest = render(&nodes, 7, Limits::default());
        assert!(rest.text.starts_with("... 7 lines above"));
        assert!(rest.text.contains("[r18]"));
        let small = render(
            &nodes,
            0,
            Limits {
                refs: 400,
                bytes: 80,
            },
        );
        assert!(small.text.lines().count() <= 4 && small.text.contains("more lines"));
    }

    #[test]
    fn values_states_and_quotes_are_shown() {
        let node = |id: &str, parent: Option<&str>, role: &str, name: &str, extra: Value| {
            let mut json = serde_json::json!({
                "nodeId": id, "role": {"value": role}, "name": {"value": name},
                "backendDOMNodeId": id.parse::<i64>().unwrap(),
            });
            if let Some(parent) = parent {
                json["parentId"] = parent.into();
            }
            for (key, value) in extra.as_object().unwrap() {
                json[key] = value.clone();
            }
            serde_json::from_value::<AxNode>(json).unwrap()
        };
        let nodes = vec![
            node(
                "1",
                None,
                "RootWebArea",
                "",
                serde_json::json!({"childIds": ["2", "3"]}),
            ),
            node(
                "2",
                Some("1"),
                "textbox",
                "Say \"hi\"",
                serde_json::json!({"value": {"value": "pear"},
                    "properties": [{"name": "disabled", "value": {"value": true}}]}),
            ),
            node(
                "3",
                Some("1"),
                "button",
                "Menu",
                serde_json::json!({"properties": [{"name": "expanded", "value": {"value": false}}]}),
            ),
        ];
        let snapshot = render(&nodes, 0, Limits::default());
        assert_eq!(
            snapshot.text,
            "- textbox \"Say \\\"hi\\\"\" value=\"pear\" disabled [r2]\n- button \"Menu\" collapsed [r3]\n"
        );
    }

    #[test]
    fn whitespace_is_folded_and_long_names_cut() {
        assert_eq!(clean("  a \n\t b ", 10), "a b");
        assert_eq!(clean("abcdef", 3), "abc…");
        assert_eq!(
            render(&[], 0, Limits::default()).text,
            "(the page has nothing to show)\n"
        );
    }
}
