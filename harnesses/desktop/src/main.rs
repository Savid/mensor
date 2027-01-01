//! A shared Linux or macOS desktop. No graphical connection until explicitly configured.
#![forbid(unsafe_code)]

mod bridge;
mod screen;
mod spec;

use bridge::Bridge;
use harness_kit::{Args, Harness, Media, Reason, Reply, Spec};
use screen::Screen;
use serde::Deserialize;
use serde_json::{Value, json};
use std::path::Path;

struct Desktop {
    policy: Value,
    screen: Option<Screen>,
    bridge: Option<Bridge>,
    /// The questions for access that macOS has shown a person, by the helper's word: each once a session.
    asked: Vec<Value>,
}

#[derive(Deserialize)]
struct Answer {
    reason: Reason,
    #[serde(default)]
    detail: String,
    #[serde(default)]
    facts: serde_json::Map<String, Value>,
    image: Option<Media>,
}

/// The fields of a listed row that are said only when they hold.
const FLAGS: [&str; 10] = [
    "active",
    "closeable",
    "editable",
    "activate",
    "focused",
    "selected",
    "checked",
    "disabled",
    "floating",
    "fullscreen",
];

/// The facts a view has told in lines of its own, or that say nothing to its reader.
const TOLD: [&str; 15] = [
    "app",
    "title",
    "url",
    "window",
    "focused",
    "truncated",
    "controls_clipped",
    "text_clipped",
    "dialog",
    "dialog_present",
    "frame",
    "width",
    "height",
    "native_width",
    "native_height",
];

/// A name in quotes. Neither a line break nor a mark that reorders text gets out of them.
fn quoted(name: &Value) -> String {
    let hidden =
        |c: char| c.is_control() || matches!(c, '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}');
    name.to_string().replace(hidden, " ")
}

/// One window, tab, application or control: its ID, what it is, its name and state.
fn row(item: &Value) -> String {
    let text = |key: &str| item[key].as_str().unwrap_or_default();
    let mut words = vec![text("id").to_owned()];
    // Names come from applications. Quoted, they cannot pass for a flag or a line.
    let plain = |c: char| c.is_ascii_alphanumeric() || "._-".contains(c);
    for word in [text("app"), text("role")] {
        if word.chars().all(plain) {
            words.extend((!word.is_empty()).then(|| word.to_owned()));
        } else {
            words.push(quoted(&json!(word)));
        }
    }
    let name = [&item["title"], &item["name"]]
        .into_iter()
        .find(|name| name.is_string());
    words.push(quoted(name.unwrap_or(&json!(""))));
    if !matches!(text("kind"), "" | "normal") {
        words.push(text("kind").to_owned());
    }
    words.extend(
        FLAGS
            .into_iter()
            .filter(|key| item[*key] == true)
            .map(str::to_owned),
    );
    if item["checked"] == false {
        words.push("unchecked".into());
    }
    if item["visible"] == false {
        words.push("hidden".into());
    }
    if item["web"] == true {
        words.push("web".into());
    }
    if !text("workspace").is_empty() {
        words.push(format!("workspace {}", item["workspace"]));
    }
    if item["at"].is_array() {
        words.push(format!("at {} size {}", item["at"], item["size"]));
    }
    words.join(" ")
}

/// What a caller reads. Lists and text leave the facts for it, so nothing is told twice.
fn view(facts: &mut serde_json::Map<String, Value>, detail: &str) -> String {
    let mut lines = Vec::new();
    let elements = facts.remove("elements");
    if elements.is_some() {
        if let (Some(app), Some(title)) = (facts.get("app"), facts.get("title")) {
            lines.push(format!("{} — {}", quoted(app), quoted(title)));
        } else if !detail.is_empty() {
            // A dialog can obscure the document and leave no window metadata.
            lines.push(detail.to_owned());
        }
        if let Some(url) = facts.get("url") {
            lines.push(format!("url {url}"));
        }
    }
    let dialog = ["dialog", "dialog_present"]
        .iter()
        .any(|key| facts.get(*key).is_some_and(|open| open != false));
    if dialog {
        lines.push("[a dialog is open]".into());
    }
    for key in ["terminal_text", "document_text"] {
        if let Some(Value::String(text)) = facts.remove(key) {
            // The bar keeps text on the screen from passing for a line of the harness.
            lines.extend(text.lines().map(|line| format!("| {line}")));
        }
    }
    for key in ["tabs", "windows", "apps"] {
        if let Some(Value::Array(rows)) = facts.remove(key) {
            if !rows.is_empty() {
                lines.push(format!("{key}:"));
            }
            lines.extend(rows.iter().map(row));
        }
    }
    if let Some(Value::Array(elements)) = elements {
        if elements.is_empty() {
            if dialog {
                lines.push("[read the dialog with look]".into());
            } else if facts.contains_key("title") {
                lines.push("[no accessible controls, use screenshot]".into());
            }
        } else {
            lines.push("controls:".into());
            lines.extend(elements.iter().map(row));
        }
        if facts.get("truncated") == Some(&Value::Bool(true)) {
            lines.push("[incomplete scan, controls read-only, use screenshot]".into());
        } else if facts.get("controls_clipped") == Some(&Value::Bool(true)) {
            lines.push("[more controls omitted, use screenshot]".into());
        }
    }
    if facts.contains_key("text_clipped") {
        lines.push("[more text omitted, scroll or use screenshot]".into());
    }
    if !lines.is_empty() {
        // The frame stays out: it changes when nothing on the screen has.
        let rest: serde_json::Map<_, _> = facts
            .iter()
            .filter(|(key, _)| !TOLD.contains(&key.as_str()))
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect();
        if !rest.is_empty() {
            lines.push(Value::Object(rest).to_string());
        }
        lines.join("\n")
    } else if facts.is_empty() {
        detail.to_owned()
    } else {
        Value::Object(facts.clone()).to_string()
    }
}

impl Answer {
    fn reply(mut self) -> Reply {
        let view = view(&mut self.facts, &self.detail);
        Reply::new(self.reason, self.detail)
            .facts(&self.facts)
            .view(view)
            .media(self.image.into_iter().collect())
    }
}

impl Desktop {
    /// Gives up the screen, and with `end` the helper and its connections.
    fn release(&mut self, end: bool) {
        if end {
            self.bridge.take();
        }
        if let Some(screen) = &self.screen {
            screen.release();
        }
    }

    fn request(&mut self, cmd: &str, args: &Args, fresh: bool) -> Result<Answer, String> {
        if self.bridge.is_none() {
            self.bridge = Some(Bridge::start(&self.policy, &self.asked)?);
        }
        let bridge = self.bridge.as_mut().ok_or("desktop helper unavailable")?;
        // Only the Linux portal may wait for an interactive capture grant.
        let timeout = if cmd == "screenshot" && self.policy["backend"] != "macos" {
            70
        } else {
            25
        };
        bridge
            .request(
                &json!({"cmd":cmd, "args":args.to_value(), "fresh":fresh}),
                timeout,
            )
            .map_err(|e| format!("{e}. Outcome of {cmd} is unknown."))
    }
}

impl Harness for Desktop {
    const NAME: &'static str = "desktop-harness";
    const VERSION: &'static str = env!("CARGO_PKG_VERSION");
    const ABOUT: &'static str =
        "A shared desktop. Look for accessible elements or take a screenshot before input.";
    const STOPS: &'static str = "End this session with the desktop. Its windows are left as they are, but an \
app it opened may close if an action is still under way, and a GTK 3 app may freeze if a dialog \
that activate opened is still open: answer it first.";
    const LEAVES: bool = true;

    fn commands() -> Vec<Spec> {
        spec::commands()
    }
    fn policy_spec() -> Spec {
        spec::policy()
    }

    fn open(_: &Path, policy: &Args) -> Result<Self, String> {
        let screen = policy
            .text("backend")
            .map(|_| Screen::new(policy))
            .transpose()?;
        Ok(Self {
            policy: policy.to_value(),
            screen,
            bridge: None,
            asked: Vec::new(),
        })
    }

    fn handle(&mut self, command: &str, args: &Args) -> Reply {
        if command == "release" {
            // The portal shares the screen, and a Mac shows that it does, until the helper goes.
            // Elsewhere it stays, since an application may depend on it: see `_do_action`.
            let backend = &self.policy["backend"];
            self.release(backend == "wayland" || backend == "macos");
            return Reply::new(Reason::Done, "released").view("released");
        }
        let Some(screen) = &self.screen else {
            return if command == "status" {
                Reply::new(Reason::Done, "")
                    .view("No desktop configured.")
                    .facts(&json!({"enabled":false}))
            } else {
                Reply::refused("Set backend in the startup policy first.")
            };
        };
        if cfg!(target_os = "macos") && self.policy["backend"] != "macos" {
            return Reply::refused("A Mac has only the macos backend");
        }
        if self.policy["backend"] == "macos"
            && self.policy["allow"]
                .as_array()
                .is_some_and(|list| !list.is_empty())
        {
            return Reply::refused("AT-SPI allow restrictions are unavailable on macOS");
        }
        if self.policy["backend"] != "macos" && self.policy["system_windows"] == true {
            return Reply::refused("system_windows is for the macos backend only");
        }
        let (lease, fresh) = match screen.acquire() {
            Ok(Some(lease)) => lease,
            Ok(None) if command == "status" => {
                return Reply::new(Reason::Done, "")
                    .view("Screen locked by another session.")
                    .facts(&json!({"backend":self.policy["backend"], "locked":true}));
            }
            Ok(None) => {
                return Reply::refused(
                    "Screen locked by another session. Nothing ran. Look again once free.",
                );
            }
            Err(e) => return Reply::error(format!("screen lock: {e}")),
        };
        let result = self.request(command, args, fresh);
        match result {
            Ok(answer) if answer.facts.contains_key("missing_permissions") => {
                // Only a helper that starts later is sure to see what a person then allows.
                self.asked.extend(answer.facts.get("asked").cloned());
                self.release(true);
                answer.reply()
            }
            Ok(answer) => {
                if !(fresh
                    && (command == "status"
                        || matches!(answer.reason, Reason::Refused | Reason::Error)))
                    && let Some(screen) = &self.screen
                {
                    screen.hold(lease);
                }
                answer.reply()
            }
            Err(e) => {
                self.release(true);
                Reply::error(e)
            }
        }
    }

    fn stop(&mut self) -> Reply {
        self.release(true);
        Reply::new(Reason::Done, "stopped")
    }
}

fn main() {
    std::process::exit(harness_kit::cli::main::<Desktop>());
}
