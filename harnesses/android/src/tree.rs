//! The screen's elements: `uiautomator dump` read, and written one line each.

use std::fmt::Write as _;

use crate::units::{Rect, Units};

/// One element on the screen.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Node {
    /// Its class, such as `android.widget.Button`.
    pub class: String,
    /// The text it shows.
    pub text: String,
    /// Its content description, what a screen reader says for it.
    pub description: String,
    /// The hint an empty text field shows.
    pub hint: String,
    /// Its resource id, such as `com.android.settings:id/title`.
    pub id: String,
    /// The app it belongs to.
    pub package: String,
    /// Where it is, in screen pixels.
    pub bounds: Rect,
    /// What can be done with it, and its state.
    pub flags: Flags,
    /// The index of the element it is inside, if any.
    pub parent: Option<usize>,
    /// It is part of a web page, read from the page itself: its text is shown at greater length.
    pub page: bool,
}

/// What can be done with an element, and its state.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "one flag per attribute uiautomator writes"
)]
pub struct Flags {
    /// It can be tapped.
    pub clickable: bool,
    /// It can be held.
    pub long_clickable: bool,
    /// It scrolls.
    pub scrollable: bool,
    /// It can be checked.
    pub checkable: bool,
    /// It is checked.
    pub checked: bool,
    /// It is disabled.
    pub disabled: bool,
    /// It has input focus.
    pub focused: bool,
    /// It is selected.
    pub selected: bool,
    /// It holds a password.
    pub password: bool,
}

/// Reads `uiautomator dump`'s XML: each `<node>`, in document order.
pub fn parse(xml: &str) -> Result<Vec<Node>, String> {
    if !xml.contains("<hierarchy") {
        return Err(format!(
            "uiautomator gave no hierarchy: {}",
            first_line(xml)
        ));
    }
    let mut nodes: Vec<Node> = Vec::new();
    // The elements the one being read is inside, innermost last.
    let mut open: Vec<usize> = Vec::new();
    let mut rest = xml;
    while let Some(at) = rest.find('<') {
        rest = &rest[at..];
        if let Some(after) = rest.strip_prefix("</node") {
            open.pop();
            rest = after;
            continue;
        }
        let Some(after) = rest.strip_prefix("<node") else {
            rest = &rest[1..];
            continue;
        };
        let (attributes, closed, after) = attributes(after)?;
        rest = after;
        let mut node = Node {
            parent: open.last().copied(),
            ..Node::default()
        };
        if !closed {
            open.push(nodes.len());
        }
        for (name, value) in attributes {
            let yes = value == "true";
            match name {
                "class" => node.class = value,
                "text" => node.text = value,
                "content-desc" => node.description = value,
                "hint" => node.hint = value,
                "resource-id" => node.id = value,
                "package" => node.package = value,
                "bounds" => {
                    node.bounds =
                        bounds(&value).ok_or_else(|| format!("bounds {value} are not read"))?;
                }
                "clickable" => node.flags.clickable = yes,
                "long-clickable" => node.flags.long_clickable = yes,
                "scrollable" => node.flags.scrollable = yes,
                "checkable" => node.flags.checkable = yes,
                "checked" => node.flags.checked = yes,
                "enabled" => node.flags.disabled = !yes,
                "focused" => node.flags.focused = yes,
                "selected" => node.flags.selected = yes,
                "password" => node.flags.password |= yes,
                _ => {}
            }
        }
        // The fallback dump can include values, even on children of a
        // password control. Redact before labels are borrowed or indexed.
        node.flags.password |= node.parent.is_some_and(|i| nodes[i].flags.password);
        if node.flags.password {
            node.text = String::new();
            node.description = String::new();
            node.hint = String::new();
        }
        nodes.push(node);
    }
    Ok(nodes)
}

/// The shell dump has no input type. A revealed password and ordinary
/// text can both have password=false. Omit editable values and descendants
/// before indexing. Preserve hints on unmarked fields. Explicit password
/// nodes and their descendants already lost their hints during parsing.
/// Return whether the listing has lost any searchable text.
pub fn redact_fallback(nodes: &mut [Node]) -> bool {
    let mut omitted = false;
    let mut hidden = Vec::with_capacity(nodes.len());
    for node in nodes {
        let hide = !node.page
            && (editable(node)
                || node.class.ends_with("AutoCompleteTextView")
                || node.parent.is_some_and(|parent| hidden[parent]));
        if hide {
            omitted |= !node.text.is_empty() || !node.description.is_empty();
            node.text.clear();
            node.description.clear();
        }
        hidden.push(hide);
    }
    omitted
}

/// A tag's attributes, whether it closed itself, and what follows it.
type Tag<'a> = (Vec<(&'a str, String)>, bool, &'a str);

/// The attributes of the tag that starts `text`, decoded, whether the tag
/// closed itself, and what follows the tag.
fn attributes(text: &str) -> Result<Tag<'_>, String> {
    let mut found = Vec::new();
    let mut rest = text;
    loop {
        rest = rest.trim_start();
        if let Some(after) = rest.strip_prefix("/>") {
            return Ok((found, true, after));
        }
        if let Some(after) = rest.strip_prefix('>') {
            return Ok((found, false, after));
        }
        let (name, after) = rest.split_once('=').ok_or("a <node> tag does not end")?;
        let quote = after
            .chars()
            .next()
            .filter(|c| *c == '"' || *c == '\'')
            .ok_or("an attribute is not quoted")?;
        let after = &after[1..];
        let end = after.find(quote).ok_or("an attribute does not end")?;
        found.push((name.trim(), unescape(&after[..end])));
        rest = &after[end + 1..];
    }
}

fn unescape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find('&') {
        out.push_str(&rest[..at]);
        rest = &rest[at..];
        let Some(end) = rest.find(';').filter(|end| *end <= 10) else {
            out.push('&');
            rest = &rest[1..];
            continue;
        };
        let entity = &rest[1..end];
        let decoded = match entity {
            "amp" => Some('&'),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "quot" => Some('"'),
            "apos" => Some('\''),
            _ => entity
                .strip_prefix("#x")
                .map(|hex| u32::from_str_radix(hex, 16))
                .or_else(|| entity.strip_prefix('#').map(str::parse))
                .and_then(Result::ok)
                .and_then(char::from_u32),
        };
        if let Some(c) = decoded {
            out.push(c);
            rest = &rest[end + 1..];
        } else {
            out.push('&');
            rest = &rest[1..];
        }
    }
    out.push_str(rest);
    out
}

/// `[x1,y1][x2,y2]`.
fn bounds(text: &str) -> Option<Rect> {
    let numbers: Vec<u32> = text
        .split(|c: char| !c.is_ascii_digit() && c != '-')
        .filter(|part| !part.is_empty())
        .map(|part| {
            part.parse::<i64>()
                .ok()
                .map(|n| u32::try_from(n.max(0)).unwrap_or(0))
        })
        .collect::<Option<_>>()?;
    let [left, top, right, bottom] = numbers[..] else {
        return None;
    };
    Some(Rect::of(
        left,
        top,
        right.saturating_sub(left),
        bottom.saturating_sub(top),
    ))
}

fn first_line(text: &str) -> &str {
    let line = text.lines().next().unwrap_or("").trim();
    &line[..line.floor_char_boundary(200)]
}

/// An element to show, and what it is called.
#[derive(Debug)]
pub struct Shown<'a> {
    /// The element.
    pub node: &'a Node,
    /// Its text, or else its description; for one that can be acted on and
    /// has neither, the text of what is inside it.
    pub label: String,
}

/// How many labels of what is inside an element name it.
const BORROWED: usize = 3;

/// The elements worth showing: on the screen, and with something to read
/// or do. An element that can be tapped, held or checked and has no label
/// of its own is named by the text inside it, and that text is not listed
/// again on its own. With `all`, every element on the screen.
pub fn shown(nodes: &[Node], all: bool, screen: (u32, u32)) -> Vec<Shown<'_>> {
    let own = |node: &Node| {
        if node.text.is_empty() {
            node.description.clone()
        } else {
            node.text.clone()
        }
    };
    // Where each element's subtree ends: the elements come parent first, so
    // an element's own are those after it up to there.
    let mut end: Vec<usize> = (1..=nodes.len()).collect();
    for index in (0..nodes.len()).rev() {
        if let Some(parent) = nodes[index].parent.filter(|&parent| parent < index) {
            end[parent] = end[parent].max(end[index]);
        }
    }
    let mut labels: Vec<String> = nodes.iter().map(own).collect();
    let mut absorbed = vec![false; nodes.len()];
    for (index, node) in nodes.iter().enumerate() {
        if !labels[index].is_empty() || !actionable(node) {
            continue;
        }
        let mut borrowed = Vec::new();
        let mut inner = index + 1;
        while inner < end[index] {
            if actionable(&nodes[inner]) {
                // What is inside another such element names that one.
                inner = end[inner];
                continue;
            }
            let label = own(&nodes[inner]);
            if !label.is_empty() && borrowed.len() < BORROWED {
                // Only suppress children whose information the parent actually carries.
                absorbed[inner] = nodes[inner].hint.is_empty()
                    && (nodes[inner].description.is_empty() || nodes[inner].description == label);
                borrowed.push(label);
            }
            inner += 1;
        }
        labels[index] = borrowed.join(" · ");
    }
    nodes
        .iter()
        .zip(labels)
        .zip(absorbed)
        .filter(|((node, _), _)| node.bounds.width > 0 && node.bounds.height > 0)
        .filter(|((node, _), _)| node.bounds.x < screen.0 && node.bounds.y < screen.1)
        .filter(|((node, label), absorbed)| {
            all || (!absorbed
                && (!label.is_empty()
                    || !node.hint.is_empty()
                    || actionable(node)
                    || node.flags.scrollable))
        })
        .map(|((node, label), _)| Shown { node, label })
        .collect()
}

/// Whether the element can be acted on: clicked, long-clicked, checked or edited.
pub fn actionable(node: &Node) -> bool {
    node.flags.clickable || node.flags.long_clickable || node.flags.checkable || editable(node)
}

fn editable(node: &Node) -> bool {
    node.class.ends_with("EditText")
}

/// What a look shows of its elements.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Written {
    /// One line per element: `e12 button "Install" @540,1820 click`.
    pub lines: String,
    /// Where element `e<i+1>` is centred, in screen pixels.
    pub centres: Vec<(u32, u32)>,
    /// How many elements were left out to keep within the bounds.
    pub left_out: usize,
}

/// The longest text shown of one element, and of one on a web page, where the text is what there is to read.
const MAX_LABEL: usize = 80;
const MAX_PAGE_LABEL: usize = 300;

/// Writes `nodes` one a line: an id, a kind, a label, where it is in
/// `units`, and what can be done. At most `max_elements` of them and about
/// `max_bytes`.
pub fn write(nodes: &[Shown<'_>], units: Units, max_elements: usize, max_bytes: usize) -> Written {
    let mut written = Written::default();
    for (index, Shown { node, label }) in nodes.iter().enumerate() {
        if index >= max_elements || written.lines.len() >= max_bytes {
            written.left_out = nodes.len() - index;
            break;
        }
        let centre = node.bounds.centre();
        let (x, y) = units.from_native(centre);
        let mut line = format!("e{} {}", index + 1, kind(&node.class));
        let most = if node.page { MAX_PAGE_LABEL } else { MAX_LABEL };
        if !label.is_empty() {
            let _ = write!(line, " {}", quoted(label, most));
        }
        if !node.text.is_empty() && !node.description.is_empty() && node.description != node.text {
            let _ = write!(line, " desc={}", quoted(&node.description, most));
        }
        if !node.hint.is_empty() && node.hint != *label {
            let _ = write!(line, " hint={}", quoted(&node.hint, most));
        }
        if label.is_empty()
            && let Some((_, id)) = node.id.split_once(":id/")
        {
            let _ = write!(line, " #{id}");
        }
        let _ = write!(line, " @{x},{y}");
        let f = node.flags;
        for (on, word) in [
            (f.clickable, "click"),
            (f.long_clickable, "hold"),
            (f.scrollable, "scroll"),
            (editable(node), "edit"),
            (f.checkable && !f.checked, "unchecked"),
            (f.checked, "checked"),
            (f.focused, "focused"),
            (f.selected, "selected"),
            (f.disabled, "disabled"),
            (f.password, "password"),
        ] {
            if on {
                line.push(' ');
                line.push_str(word);
            }
        }
        line.push('\n');
        written.lines.push_str(&line);
        written.centres.push(centre);
    }
    written
}

/// A short kind for a class: `button`, `text`, `image`, `edit`, `view`.
fn kind(class: &str) -> String {
    let short = class.rsplit('.').next().unwrap_or(class);
    match short {
        "TextView" => "text".into(),
        "ImageView" => "image".into(),
        "EditText" | "AutoCompleteTextView" => "edit".into(),
        "View" | "ViewGroup" => "view".into(),
        short if short.ends_with("Layout") => "view".into(),
        short => short.to_ascii_lowercase(),
    }
}

fn quoted(text: &str, most: usize) -> String {
    let mut out = String::from("\"");
    for (count, c) in text.chars().enumerate() {
        if count == most {
            out.push('…');
            break;
        }
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            c if c.is_control() => out.push(' '),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `uiautomator dump --compressed` of Settings on a phone, with every
    /// text, description and hint replaced.
    const SETTINGS: &str = include_str!("../tests/fixtures/settings.xml");

    #[test]
    fn a_dump_is_read_node_by_node() {
        let nodes = parse(SETTINGS).unwrap();
        assert!(nodes.len() > 10, "{}", nodes.len());
        assert!(
            nodes
                .iter()
                .all(|node| node.package == "com.android.settings"
                    || node.package == "com.android.systemui")
        );
        let root = &nodes[0];
        assert_eq!(root.bounds, Rect::of(0, 0, 1440, 3040));
        assert!(nodes.iter().skip(1).all(|node| node.parent.is_some()));
        assert!(nodes.iter().any(|node| node.flags.scrollable));
        let shown = shown(&nodes, false, (1440, 3040));
        let written = write(&shown, Units::new((1440, 3040)), 300, 16 * 1024);
        // Each row is a tappable container, named by the title and summary
        // inside it, which are not listed again.
        let lines: Vec<&str> = written.lines.lines().collect();
        assert_eq!(lines.len(), 12, "{}", written.lines);
        assert_eq!(lines[0], "e1 view \"Text 1\" @371,138 click");
        assert_eq!(
            lines[1],
            "e2 scrollview #main_content_scrollable_container @371,871 scroll"
        );
        assert_eq!(lines[2], "e3 view \"Text 2 · Text 3\" @371,295 click");
        assert!(!written.lines.contains(" text \""));
        // With all, the absorbed texts are listed too.
        assert!(super::shown(&nodes, true, (1440, 3040)).len() > 30);
    }

    #[test]
    fn a_deep_chain_of_unnamed_buttons_is_shown_in_linear_time() {
        // Each button is inside the one before, and only the last has text:
        // each names itself by what is inside it, so all are walked, and
        // walking each one's subtree again would be quadratic at least.
        let depth: usize = 50_000;
        let nodes: Vec<Node> = (0..depth)
            .map(|index| Node {
                class: "android.widget.Button".into(),
                text: if index + 1 == depth {
                    "Deep".into()
                } else {
                    String::new()
                },
                bounds: Rect::of(0, 0, 10, 10),
                flags: Flags {
                    clickable: index % 2 == 0,
                    ..Flags::default()
                },
                parent: index.checked_sub(1),
                ..Node::default()
            })
            .collect();
        let started = std::time::Instant::now();
        let shown = shown(&nodes, false, (100, 100));
        assert!(started.elapsed() < std::time::Duration::from_secs(2));
        // The text names the button it is in, and only that one.
        let named: Vec<&str> = shown
            .iter()
            .filter(|shown| !shown.label.is_empty())
            .map(|shown| shown.label.as_str())
            .collect();
        assert_eq!(named, ["Deep"]);
        assert_eq!(shown.len(), depth / 2);
    }

    #[test]
    fn password_values_never_become_labels_or_searchable_text() {
        let nodes = parse(
            r#"<hierarchy>
              <node class="android.widget.EditText" text="Value 1" hint="Hint 1" content-desc="Description 1"
                    focused="true" resource-id="org.example:id/field" bounds="[0,0][100,40]" password="true">
                <node text="Value 2" password="false" bounds="[0,0][60,20]" />
              </node>
              <node class="android.widget.TextView" text="Text 3" bounds="[0,40][100,80]" />
            </hierarchy>"#,
        )
        .unwrap();
        for field in &nodes[..2] {
            assert!(field.text.is_empty() && field.description.is_empty() && field.hint.is_empty());
        }
        for all in [false, true] {
            let visible = shown(&nodes, all, (100, 100));
            let lines = write(&visible, Units::new((100, 100)), 10, 1024).lines;
            assert!(lines.contains("edit #field @50,20 edit focused password"));
            assert!(lines.contains("Text 3"));
            assert!(!lines.contains("Value"));
        }
    }

    #[test]
    fn entities_and_odd_attributes_are_read() {
        let xml = r#"<?xml version='1.0' ?><hierarchy rotation="0"><node text="a &amp; b &lt;c&gt; &quot;d&quot; &#10;&#x41;" content-desc='x > y' class="android.widget.Button" bounds="[0,0][100,50]" clickable="true" enabled="false" /></hierarchy>UI hierchary dumped to: /dev/stdout"#;
        let nodes = parse(xml).unwrap();
        assert_eq!(nodes.len(), 1);
        assert_eq!(nodes[0].text, "a & b <c> \"d\" \nA");
        assert_eq!(nodes[0].description, "x > y");
        assert!(nodes[0].flags.clickable && nodes[0].flags.disabled);
        assert!(
            parse("ERROR: could not get idle state.")
                .unwrap_err()
                .contains("could not get idle state")
        );
    }

    #[test]
    fn elements_are_written_with_ids_in_screen_units() {
        let button = Node {
            class: "android.widget.Button".into(),
            text: "Install \"now\"".into(),
            bounds: Rect::of(400, 1800, 280, 40),
            flags: Flags {
                clickable: true,
                ..Flags::default()
            },
            ..Node::default()
        };
        let icon = Node {
            class: "android.widget.ImageView".into(),
            id: "com.example:id/menu".into(),
            bounds: Rect::of(0, 0, 100, 100),
            flags: Flags {
                clickable: true,
                ..Flags::default()
            },
            ..Node::default()
        };
        let hidden = Node {
            text: "off screen".into(),
            bounds: Rect::of(0, 5000, 10, 10),
            ..Node::default()
        };
        let filler = Node {
            class: "android.widget.FrameLayout".into(),
            bounds: Rect::of(0, 0, 10, 10),
            ..Node::default()
        };
        let nodes = [button, icon, hidden, filler];
        let units = Units::new((1440, 3040));
        let shown = shown(&nodes, false, (1440, 3040));
        assert_eq!(shown.len(), 2);
        let written = write(&shown, units, 300, 16 * 1024);
        assert_eq!(
            written.lines,
            "e1 button \"Install \\\"now\\\"\" @279,939 click\ne2 image #menu @26,26 click\n"
        );
        assert_eq!(written.centres, [(540, 1820), (50, 50)]);
        assert_eq!(written.left_out, 0);
        let one = write(&shown, units, 1, 16 * 1024);
        assert_eq!((one.centres.len(), one.left_out), (1, 1));
        assert_eq!(super::shown(&nodes, true, (1440, 3040)).len(), 3);
    }

    #[test]
    fn a_long_label_is_cut() {
        let long = "x".repeat(200);
        assert_eq!(quoted(&long, MAX_LABEL).chars().count(), MAX_LABEL + 3);
    }
}
