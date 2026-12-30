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

use crate::lines::Line;
use crate::secret::Secrets;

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

    /// What the addresses on its site begin with, such as `https://example.org`.
    fn site(&self) -> &str {
        let url = self.root().and_then(|root| property(root, "url"));
        let url = url.and_then(Value::as_str).unwrap_or_default();
        let host = url.find("://").map_or(url.len(), |at| at + 3);
        url[host..].find('/').map_or("", |path| &url[..host + path])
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

/// A page's tree, a line for each element and each text.
#[derive(Debug, Default)]
pub(crate) struct Snapshot {
    pub(crate) lines: Vec<Line>,
    /// Every ref in the tree.
    pub(crate) refs: HashSet<Ref>,
    /// What the page says, without this harness's words for it: its running text, then each name and value.
    pub(crate) said: String,
    /// Nothing of it was left out.
    pub(crate) whole: bool,
}

/// Nodes left out with everything under them.
const DROPPED: &[&str] = &["InlineTextBox", "ListMarker", "LineBreak"];

/// Nodes with no name that are not shown themselves: their children take
/// their place.
const PLAIN: &[&str] = &[
    "MenuListPopup",
    "strong",
    "emphasis",
    "code",
    "mark",
    "time",
    "RootWebArea",
    "generic",
    "none",
    "presentation",
    "LabelText",
    "paragraph",
    "group",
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
];

/// The most characters of an element's name or value shown, and of a line of text: a longer text takes more lines.
const NAME: usize = 200;
const TEXT: usize = 300;

/// How deep the tree is followed. A page deeper than this is shown to here.
const MAX_DEPTH: usize = 256;

/// Renders a page's `documents`, with `secrets` blanked. `clickable` has a ref whatever its role.
pub(crate) fn render(
    documents: &[Document],
    clickable: &HashSet<Ref>,
    secrets: &Secrets,
) -> Snapshot {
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
        clickable,
        secrets,
        site: documents.first().map(Document::site).unwrap_or_default(),
        run: String::new(),
        lines: Vec::new(),
        refs: HashSet::new(),
        texts: String::new(),
        names: String::new(),
        whole: true,
    };
    walk.document(None, 0, 0);
    walk.flush(0);
    Snapshot {
        said: format!("{}\n{}", secrets.clean(&walk.texts), walk.names),
        lines: walk.lines,
        refs: walk.refs,
        whole: walk.whole,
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
    clickable: &'a HashSet<Ref>,
    /// One that several texts make up is whole only here.
    secrets: &'a Secrets,
    /// What the addresses on the page's own site begin with.
    site: &'a str,
    /// The text since the last line, which runs on until another begins.
    run: String,
    lines: Vec<Line>,
    refs: HashSet<Ref>,
    texts: String,
    names: String,
    whole: bool,
}

impl Walk<'_> {
    /// Adds the lines of the document in `owner`, if one is there.
    fn document(&mut self, owner: Option<Ref>, depth: usize, level: usize) {
        let Some(tree) = self.trees.get(&owner) else {
            return;
        };
        let around = self.tree.replace(tree);
        if let Some(root) = tree.document.root() {
            self.node(root, depth, level);
        } else if owner.is_some() {
            self.left_out(depth, "(this frame could not be read)");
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

    /// Adds the running text, if there is any, as lines at `depth`.
    fn flush(&mut self, depth: usize) {
        let text = self.secrets.clean(&std::mem::take(&mut self.run));
        if !text.is_empty() {
            let pieces = pieces(&text, TEXT).into_iter();
            self.lines
                .extend(pieces.map(|piece| Line::text(depth, format!("- text: {piece}"))));
        }
    }

    /// Says, once in a place, that a part of the page is not shown.
    fn left_out(&mut self, depth: usize, why: &str) {
        self.whole = false;
        if self.lines.last().is_none_or(|line| line.text != why) {
            self.lines.push(Line::text(depth, why.to_owned()));
        }
    }

    /// Adds the lines of `node` and its children at `depth`.
    fn node(&mut self, node: &AxNode, depth: usize, level: usize) {
        if level > MAX_DEPTH {
            self.left_out(depth, "(what is deeper in the page is not shown)");
            return;
        }
        let role = text_of(node.role.as_ref());
        let line = node.ignored || !INLINE.contains(&role.as_str());
        if line {
            self.texts.push('\n');
            self.flush(depth);
        }
        if !DROPPED.contains(&role.as_str()) {
            self.show(node, &role, depth, level);
        }
        if line {
            self.texts.push('\n');
            self.flush(depth);
        }
    }

    /// [`Walk::node`], for a node of a `role` that is not left out.
    fn show(&mut self, node: &AxNode, role: &str, depth: usize, level: usize) {
        if role == "StaticText" && !node.ignored {
            // As it is, a space at either end included.
            let text = text_of(node.name.as_ref());
            self.texts.push_str(&text);
            self.run.push_str(&text);
            return;
        }
        // The browser names a cell that only lays the page out by all it holds.
        let full = if role.starts_with("LayoutTable") {
            String::new()
        } else {
            self.secrets.clean(&text_of(node.name.as_ref()))
        };
        let id = self.named(node);
        let clickable = !node.ignored && id.is_some_and(|id| self.clickable.contains(&id));
        let plain =
            node.ignored || (full.is_empty() && PLAIN.contains(&role) && !flag(node, "focusable"));
        // The page itself is not a line: its title heads the result.
        if role == "RootWebArea" || (plain && !clickable) {
            self.children(node, depth, level);
            return;
        }
        self.flush(depth);

        let value = self.secrets.clean(&text_of(node.value.as_ref()));
        let role = if plain { "clickable" } else { role };
        let mut line = String::new();
        let mut name = String::new();
        for (what, text) in [("", &full), ("value=", &value)] {
            if !text.is_empty() {
                self.names.push_str(text);
                self.names.push('\n');
                let into = if what.is_empty() {
                    &mut name
                } else {
                    &mut line
                };
                let _ = write!(into, " {what}{}", quoted(text, NAME));
            }
        }
        for state in states(node) {
            let _ = write!(line, " {state}");
        }
        let active = clickable || ACTIVE.contains(&role) || flag(node, "focusable");
        let id = id.filter(|_| active);
        if let Some(id) = id {
            self.refs.insert(id);
            let _ = write!(line, " [{id}]");
        }
        if role == "link"
            && let Some(url) = property(node, "url").and_then(Value::as_str)
        {
            let url = clean(url);
            let _ = write!(line, " -> {}", cut(self.short(&url), 120));
        }
        let at = self.lines.len();
        let said = self.texts.len();
        self.lines.push(Line {
            depth,
            text: String::new(),
            id,
        });
        self.children(node, depth + 1, level);
        self.flush(depth + 1);
        // What is in it may say its name or its value again: one of the two is enough.
        let under = &self.lines[at + 1..];
        let again = |text: &str| !text.is_empty() && same(text, &self.texts[said..]);
        let shown = if value.is_empty() { &full } else { &value };
        if again(shown) && shown.chars().count() <= NAME && under.iter().all(Line::is_text) {
            self.lines.truncate(at + 1);
        } else if id.is_none() && !under.is_empty() && again(&full) {
            name.clear();
        }
        let mut text = format!("- {role}{name}{line}");
        // A node with one line under it reads better as one line: `- listitem: Apple`.
        if name.is_empty()
            && self.lines.len() == at + 2
            && let Some(child) = self
                .lines
                .pop_if(|child| child.is_text() || (id.is_none() && !child.text.is_empty()))
        {
            // An element in it is told from text that reads like one.
            let _ = match child.text.strip_prefix("- text: ") {
                Some(said) => write!(text, ": {said}"),
                None => write!(text, " > {}", child.text.trim_start_matches("- ")),
            };
            self.lines[at].id = id.or(child.id);
        }
        self.lines[at].text = text;
    }

    /// `url` as it is shown: from its path when it is of the page's own site.
    fn short<'u>(&self, url: &'u str) -> &'u str {
        url.strip_prefix(self.site)
            .filter(|path| !self.site.is_empty() && path.starts_with('/'))
            .unwrap_or(url)
    }

    fn children(&mut self, node: &AxNode, depth: usize, level: usize) {
        for id in &node.child_ids {
            if let Some(child) = self.tree.and_then(|tree| tree.by_id.get(id.as_str())) {
                self.node(child, depth, level + 1);
            }
        }
        if let Some(owner) = self.named(node) {
            self.document(Some(owner), depth, level + 1);
        }
    }
}

/// Whether two texts are the same but for their spaces.
fn same(one: &str, other: &str) -> bool {
    let of = |c: &char| !c.is_whitespace();
    one.chars().filter(of).eq(other.chars().filter(of))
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
            // Not only on: a text may be wrong in its spelling.
            "invalid" if on || matches!(value, Some(Value::String(s)) if s != "false") => {
                states.push("invalid".into());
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

/// `text` on one line, as it is seen: its runs of whitespace made one space, as are the control characters, which a
/// terminal would act on, and without what takes no space, or turns the text around it.
pub(crate) fn clean(text: &str) -> String {
    let unseen = |c: &char| matches!(c, '\u{ad}' | '\u{200b}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}');
    let seen: String = text.chars().filter(|c| !unseen(c)).collect();
    let words = seen.split(|c: char| c.is_whitespace() || c.is_control());
    let words: Vec<&str> = words.filter(|word| !word.is_empty()).collect();
    words.join(" ")
}

/// `text` in quotes it cannot end, cut to `max` characters.
pub(crate) fn quoted(text: &str, max: usize) -> String {
    let text = cut(text, max).replace('\\', "\\\\").replace('"', "\\\"");
    format!("\"{text}\"")
}

/// `text` cut to `max` characters.
pub(crate) fn cut(text: &str, max: usize) -> String {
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
    use crate::lines::window;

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
        let snapshot = render(&fixture(), &HashSet::new(), &Secrets::default());
        let goldens = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/goldens");
        harness_kit::golden::check(&goldens, "form.snapshot", &window(&snapshot.lines, 0).0)
            .unwrap();
        assert_eq!(
            snapshot.refs,
            HashSet::from([3, 15, 18, 4].map(|node| Ref { frame: 0, node }))
        );
    }

    fn node(id: &str, parent: Option<&str>, role: &str, name: &str, extra: &Value) -> AxNode {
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
        serde_json::from_value(json).unwrap()
    }

    /// The lines of nodes given as id, parent, role and name, the first the page.
    fn lines(nodes: &[(u32, u32, &str, &str)], clickable: &[i64]) -> String {
        let nodes = nodes.iter().map(|&(id, parent, role, name)| {
            let under = nodes.iter().filter(|other| other.1 == id && other.0 != id);
            let children: Vec<String> = under.map(|other| other.0.to_string()).collect();
            let parent = (parent != 0).then(|| parent.to_string());
            let extra = serde_json::json!({"childIds": children});
            node(&id.to_string(), parent.as_deref(), role, name, &extra)
        });
        let clickable = clickable.iter().map(|&node| Ref { frame: 0, node });
        let page = page(nodes.collect());
        window(
            &render(&page, &clickable.collect(), &Secrets::default()).lines,
            0,
        )
        .0
    }

    #[test]
    fn a_page_says_each_thing_once() {
        // A name its own text spells out, in however many parts.
        let link = lines(
            &[
                (1, 0, "RootWebArea", ""),
                (2, 1, "link", "Issues (5k+)"),
                (3, 2, "StaticText", "Issues"),
                (4, 2, "StaticText", "("),
                (5, 2, "StaticText", "5k+)"),
            ],
            &[],
        );
        assert_eq!(link, "- link \"Issues (5k+)\" [r2]\n");
        // Text that is not its name is kept.
        let cart = lines(
            &[
                (1, 0, "RootWebArea", ""),
                (2, 1, "button", "Cart, 12 items"),
                (3, 2, "StaticText", "12"),
            ],
            &[],
        );
        assert_eq!(cart, "- button \"Cart, 12 items\" [r2]\n  - text: 12\n");
        // What says it again and can be acted on is what is kept.
        let heading = lines(
            &[
                (1, 0, "RootWebArea", ""),
                (2, 1, "heading", "Pear tart"),
                (3, 2, "link", "Pear"),
                (4, 3, "StaticText", "Pear"),
                (5, 2, "StaticText", " tart"),
            ],
            &[],
        );
        assert_eq!(
            heading,
            "- heading\n  - link \"Pear\" [r3]\n  - text: tart\n"
        );
    }

    #[test]
    fn a_line_of_text_is_one_line_and_a_block_ends_it() {
        let text = lines(
            &[
                (1, 0, "RootWebArea", ""),
                (2, 1, "paragraph", ""),
                (3, 2, "StaticText", "Total: "),
                (4, 2, "strong", ""),
                (5, 4, "StaticText", "42"),
                (6, 2, "StaticText", " items"),
                (7, 1, "paragraph", ""),
                (8, 7, "StaticText", "In stock"),
            ],
            &[],
        );
        assert_eq!(text, "- text: Total: 42 items\n- text: In stock\n");
    }

    #[test]
    fn values_states_and_quotes_are_shown() {
        let nodes = vec![
            node(
                "1",
                None,
                "RootWebArea",
                "",
                &serde_json::json!({"childIds": ["2", "3"]}),
            ),
            node(
                "2",
                Some("1"),
                "textbox",
                "Say \"hi\"",
                &serde_json::json!({"value": {"value": "pear"},
                    "properties": [{"name": "disabled", "value": {"value": true}}]}),
            ),
            node(
                "3",
                Some("1"),
                "button",
                "Menu",
                &serde_json::json!({"properties": [{"name": "expanded", "value": {"value": false}}]}),
            ),
        ];
        let snapshot = render(&page(nodes), &HashSet::new(), &Secrets::default());
        assert_eq!(
            window(&snapshot.lines, 0).0,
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
            window(&render(&[], &HashSet::new(), &Secrets::default()).lines, 0).0,
            "(the page has nothing to show)\n"
        );
    }
}
