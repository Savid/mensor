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
//! same page still works. What a frame shows is under the frame's line. A
//! frame of another site is a process of its own, whose nodes have numbers
//! of their own: a ref in it is `f2r15`.

use std::collections::{HashMap, HashSet};
use std::fmt::{self, Write};

use serde::Deserialize;
use serde_json::Value;

/// An element of a page: its node, in the page's own process (`frame` 0) or in that of a frame of another site.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct Ref {
    pub(crate) frame: u32,
    pub(crate) node: i64,
}

impl Ref {
    /// The element `text` names, brackets or not.
    pub(crate) fn parse(text: &str) -> Option<Ref> {
        let text = text.trim().trim_start_matches('[').trim_end_matches(']');
        let (frame, node) = text.split_once(['r', 'R']).unwrap_or(("", text));
        let frame = match frame {
            "" => 0,
            frame => frame.strip_prefix(['f', 'F'])?.parse().ok()?,
        };
        let node = node.parse().ok()?;
        Some(Ref { frame, node })
    }
}

impl fmt::Display for Ref {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.frame != 0 {
            write!(f, "f{}", self.frame)?;
        }
        write!(f, "r{}", self.node)
    }
}

/// What one document of a page shows.
#[derive(Debug)]
pub(crate) struct Document {
    /// The process its nodes are in, as in [`Ref`].
    pub(crate) frame: u32,
    /// The frame element it is in, or `None` for the page's own.
    pub(crate) owner: Option<Ref>,
    /// Its tree: empty if it could not be read.
    pub(crate) nodes: Vec<AxNode>,
}

impl Document {
    fn root(&self) -> Option<&AxNode> {
        let top = self.nodes.iter().find(|n| n.parent_id.is_none());
        top.or_else(|| self.nodes.first())
    }

    /// The document itself, as a node.
    pub(crate) fn node(&self) -> Option<Ref> {
        let node = self.root()?.backend_dom_node_id?;
        Some(Ref {
            frame: self.frame,
            node,
        })
    }

    /// The frames it shows.
    pub(crate) fn frames(&self) -> Vec<Ref> {
        self.nodes
            .iter()
            .filter(|node| !node.ignored && text_of(node.role.as_ref()).starts_with("Iframe"))
            .filter_map(|node| {
                Some(Ref {
                    frame: self.frame,
                    node: node.backend_dom_node_id?,
                })
            })
            .collect()
    }
}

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
    pub(crate) refs: HashSet<Ref>,
    /// Every element, a line each, its text and address whole, to look for text in, and for a change.
    pub(crate) whole: String,
    /// What the page says, without this harness's words for it: its running text, then each name and value.
    pub(crate) said: String,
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

/// Nodes whose text runs on in the line around them; any other begins and ends one of its own. A `span` is no node.
const INLINE: &[&str] = &[
    "StaticText",
    "InlineTextBox",
    "LabelText",
    "link",
    "strong",
    "emphasis",
    "code",
    "mark",
    "time",
    "superscript",
    "subscript",
    "insertion",
    "deletion",
    "Abbr",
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

/// The most characters of an element's name or value shown, and of a line of text: a longer text takes more lines.
const NAME: usize = 200;
const TEXT: usize = 300;

/// How deep the tree is followed. A page deeper than this is shown to here.
const MAX_DEPTH: usize = 256;

struct Line {
    depth: usize,
    text: String,
    has_ref: bool,
}

/// Renders a page's `documents`, starting at line `from` of the whole rendering.
pub(crate) fn render(documents: &[Document], from: usize, limits: Limits) -> Snapshot {
    let trees: HashMap<Option<Ref>, Tree> = documents
        .iter()
        .map(|document| {
            let nodes = document.nodes.iter();
            let by_id = nodes.map(|n| (n.node_id.as_str(), n)).collect();
            (document.owner, Tree { document, by_id })
        })
        .collect();
    let mut walk = Walk {
        trees: &trees,
        tree: None,
        lines: Vec::new(),
        refs: HashSet::new(),
        whole: String::new(),
        texts: String::new(),
        names: String::new(),
    };
    walk.document(None, 0, 0);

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
    Snapshot {
        text,
        refs: walk.refs,
        whole: walk.whole,
        said: format!("{}\n{}", clean(&walk.texts), walk.names),
        lines: total,
        shown: end - from.min(total),
    }
}

/// A document, and its nodes by their ids.
struct Tree<'a> {
    document: &'a Document,
    by_id: HashMap<&'a str, &'a AxNode>,
}

struct Walk<'a> {
    /// Each document by the frame element it is in.
    trees: &'a HashMap<Option<Ref>, Tree<'a>>,
    /// The one being walked.
    tree: Option<&'a Tree<'a>>,
    lines: Vec<Line>,
    refs: HashSet<Ref>,
    whole: String,
    texts: String,
    names: String,
}

impl Walk<'_> {
    /// Adds the lines of the document in `owner`, if one is there.
    fn document(&mut self, owner: Option<Ref>, depth: usize, level: usize) {
        let Some(tree) = self.trees.get(&owner) else {
            return;
        };
        let around = self.tree.replace(tree);
        if let Some(root) = tree.document.root() {
            self.node(root, depth, "", level);
        } else if owner.is_some() {
            let text = "(this frame could not be read)".to_owned();
            let _ = writeln!(self.whole, "{text}");
            self.lines.push(Line {
                depth,
                text,
                has_ref: false,
            });
        }
        self.tree = around;
    }

    /// The name of `node` in the document being walked.
    fn named(&self, node: &AxNode) -> Option<Ref> {
        Some(Ref {
            frame: self.tree?.document.frame,
            node: node.backend_dom_node_id?,
        })
    }

    /// Adds the lines of `node` and its children at `depth`. `above` is the
    /// name of the nearest node shown above it, if it is shown whole.
    fn node(&mut self, node: &AxNode, depth: usize, above: &str, level: usize) {
        if level > MAX_DEPTH {
            return;
        }
        let role = text_of(node.role.as_ref());
        let line = node.ignored || !INLINE.contains(&role.as_str());
        if line {
            self.texts.push('\n');
        }
        if !DROPPED.contains(&role.as_str()) {
            self.show(node, &role, depth, above, level);
        }
        if line {
            self.texts.push('\n');
        }
    }

    /// [`Walk::node`], for a node of a `role` that is not left out.
    fn show(&mut self, node: &AxNode, role: &str, depth: usize, above: &str, level: usize) {
        let full = clean(&text_of(node.name.as_ref()));
        let name = cut(&full, NAME);
        // The page itself is not a line: its title heads the result.
        if node.ignored
            || role == "RootWebArea"
            || (name.is_empty() && PLAIN.contains(&role) && !flag(node, "focusable"))
        {
            self.children(node, depth, above, level);
            return;
        }
        if role == "StaticText" {
            // As it is, a space at either end included.
            self.texts.push_str(&text_of(node.name.as_ref()));
            if !full.is_empty() && full != above {
                let _ = writeln!(self.whole, "- text: {full}");
                self.lines
                    .extend(pieces(&full, TEXT).into_iter().map(|piece| Line {
                        depth,
                        text: format!("- text: {piece}"),
                        has_ref: false,
                    }));
            }
            return;
        }

        let value = clean(&text_of(node.value.as_ref()));
        let mut line = format!("- {role}");
        self.whole.push_str(&line);
        for (what, text) in [("", &full), ("value=", &value)] {
            if !text.is_empty() && (what.is_empty() || value != full) {
                self.names.push_str(text);
                self.names.push('\n');
                let shown = cut(text, NAME).replace('"', "\\\"");
                let _ = write!(line, " {what}\"{shown}\"");
                let _ = write!(self.whole, " {what}\"{text}\"");
            }
        }
        for state in states(node) {
            let _ = write!(line, " {state}");
            let _ = write!(self.whole, " {state}");
        }
        let active = ACTIVE.contains(&role) || flag(node, "focusable");
        let id = self.named(node).filter(|_| active);
        if let Some(id) = id {
            self.refs.insert(id);
            let _ = write!(line, " [{id}]");
        }
        if role == "link"
            && let Some(url) = property(node, "url").and_then(Value::as_str)
        {
            let url = clean(url);
            let _ = write!(line, " -> {}", cut(&url, 120));
            let _ = write!(self.whole, " -> {url}");
        }
        self.whole.push('\n');

        let at = self.lines.len();
        self.lines.push(Line {
            depth,
            text: line,
            has_ref: id.is_some(),
        });
        let above = if name == full { &full } else { "" };
        self.children(node, depth + 1, above, level);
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
            if let Some(child) = self.tree.and_then(|tree| tree.by_id.get(id.as_str())) {
                self.node(child, depth, above, level + 1);
            }
        }
        if let Some(owner) = self.named(node) {
            self.document(Some(owner), depth, level + 1);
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

/// `text` on one line, its runs of whitespace made one space.
pub(crate) fn clean(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// `text` cut to `max` characters.
fn cut(text: &str, max: usize) -> String {
    match text.char_indices().nth(max) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text.to_owned(),
    }
}

/// `text`, on one line, in pieces of at most `max` characters, each ending with a word where one ends in it.
fn pieces(text: &str, max: usize) -> Vec<&str> {
    let mut pieces = Vec::new();
    let mut rest = text;
    while let Some((end, _)) = rest.char_indices().nth(max) {
        let end = if rest[end..].starts_with(' ') {
            end
        } else {
            rest[..end].rfind(' ').unwrap_or(end)
        };
        pieces.push(&rest[..end]);
        rest = rest[end..].trim_start();
    }
    pieces.push(rest);
    pieces
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A page of one document.
    fn page(nodes: Vec<AxNode>) -> [Document; 1] {
        [Document {
            frame: 0,
            owner: None,
            nodes,
        }]
    }

    fn fixture() -> [Document; 1] {
        #[derive(Deserialize)]
        struct Tree {
            nodes: Vec<AxNode>,
        }
        let tree: Tree = serde_json::from_str(include_str!("../tests/fixtures/form.json")).unwrap();
        page(tree.nodes)
    }

    #[test]
    fn a_ref_is_read_as_it_is_shown() {
        for (text, frame, node) in [("r15", 0, 15), ("f2r15", 2, 15)] {
            let named = Ref { frame, node };
            assert_eq!(named.to_string(), text);
            assert_eq!(Ref::parse(text), Some(named));
            assert_eq!(Ref::parse(&format!("[{text}]")), Some(named));
        }
        assert_eq!(Ref::parse("15"), Ref::parse("r15"));
        for not in ["", "r", "fr1", "2r15", "fxr1", "button"] {
            assert_eq!(Ref::parse(not), None, "{not}");
        }
    }

    #[test]
    fn a_recorded_page_reads_as_lines_with_refs() {
        let snapshot = render(&fixture(), 0, Limits::default());
        let goldens = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/goldens");
        harness_kit::golden::check(&goldens, "form.snapshot", &snapshot.text).unwrap();
        assert_eq!(
            snapshot.refs,
            HashSet::from([3, 15, 18, 4].map(|node| Ref { frame: 0, node }))
        );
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
        assert!(cut.refs.contains(&Ref { frame: 0, node: 18 }));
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
        let snapshot = render(&page(nodes), 0, Limits::default());
        assert_eq!(
            snapshot.text,
            "- textbox \"Say \\\"hi\\\"\" value=\"pear\" disabled [r2]\n- button \"Menu\" collapsed [r3]\n"
        );
    }

    #[test]
    fn whitespace_is_folded_long_names_are_cut_and_long_text_split() {
        assert_eq!(clean("  a \n\t b "), "a b");
        assert_eq!(cut("abcdef", 3), "abc…");
        assert_eq!(pieces("ab cd é fghijk", 5), ["ab cd", "é", "fghij", "k"]);
        assert_eq!(pieces("éééé éé", 3), ["ééé", "é", "éé"]);
        assert_eq!(
            render(&[], 0, Limits::default()).text,
            "(the page has nothing to show)\n"
        );
    }
}
