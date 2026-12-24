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

impl Answer {
    fn reply(self, compact: bool) -> Reply {
        // Tools already receive structured facts. Keep the compact view from
        // repeating an entire list of windows, applications or AT-SPI tree.
        let view = if compact && !self.facts.is_empty() {
            self.facts
                .get("sent")
                .or_else(|| self.facts.get("title"))
                .and_then(Value::as_str)
                .unwrap_or("See facts")
                .to_owned()
        } else if let Some(elements) = self.facts.get("elements").and_then(Value::as_array) {
            // A dialog can obscure the document and leave no window metadata.
            let mut lines = Vec::new();
            if let (Some(app), Some(title)) = (self.facts.get("app"), self.facts.get("title")) {
                lines.push(format!("{app} — {title}"));
            } else if !self.detail.is_empty() {
                lines.push(self.detail.clone());
            }
            if let (Some(url), Some(tabs)) = (self.facts.get("url"), self.facts.get("tabs")) {
                lines.push(format!("url {url} tabs {tabs}"));
            }
            if let Some(text) = self.facts.get("terminal_text").and_then(Value::as_str) {
                lines.push(text.to_owned());
            }
            if let Some(text) = self.facts.get("document_text").and_then(Value::as_str) {
                lines.push(text.to_owned());
            }
            for e in elements {
                let state = ["editable", "activate", "focused", "disabled", "checked"]
                    .into_iter()
                    .filter(|key| e[*key] == true)
                    .collect::<Vec<_>>()
                    .join(" ");
                lines.push(
                    format!(
                        "{} {} {} {state}",
                        e["id"].as_str().unwrap_or_default(),
                        e["role"].as_str().unwrap_or_default(),
                        e["name"]
                    )
                    .trim_end()
                    .to_owned(),
                );
            }
            if self.facts.get("truncated") == Some(&Value::Bool(true)) {
                lines.push("[incomplete scan, controls read-only]".into());
            } else if self.facts.get("controls_clipped") == Some(&Value::Bool(true)) {
                lines.push("[more controls omitted]".into());
            }
            lines.join("\n")
        } else if self.facts.is_empty() {
            self.detail.clone()
        } else {
            Value::Object(self.facts.clone()).to_string()
        };
        Reply::new(self.reason, self.detail)
            .facts(&self.facts)
            .view(view)
            .media(self.image.into_iter().collect())
    }
}

impl Desktop {
    fn release(&mut self) {
        self.bridge.take();
        if let Some(screen) = &self.screen {
            screen.release();
        }
    }

    fn request(&mut self, cmd: &str, args: &Args, fresh: bool) -> Result<Answer, String> {
        if self.bridge.is_none() {
            self.bridge = Some(Bridge::start(&self.policy)?);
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
app it opened may close if an action is still under way.";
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
        })
    }

    fn handle(&mut self, command: &str, args: &Args) -> Reply {
        if command == "release" {
            self.release();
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
        if self.policy["backend"] == "macos" {
            if self.policy["allow"]
                .as_array()
                .is_some_and(|list| !list.is_empty())
            {
                return Reply::refused("AT-SPI allow restrictions are unavailable on macOS");
            }
            for key in ["target_checks", "terminal_text"] {
                if self.policy[key] == true {
                    return Reply::refused(format!("{key} is unavailable on macOS"));
                }
            }
        }
        let (lease, fresh) = match screen.acquire() {
            Ok(Some(lease)) => lease,
            Ok(None) => {
                return Reply::refused(
                    "Screen locked by another session. Nothing ran. Look again once free.",
                );
            }
            Err(e) => return Reply::error(format!("screen lock: {e}")),
        };
        let result = self.request(command, args, fresh);
        match result {
            Ok(answer) => {
                if !(fresh && (command == "status" || answer.reason == Reason::Refused))
                    && let Some(screen) = &self.screen
                {
                    screen.hold(lease);
                }
                answer.reply(self.policy["compact"] == true)
            }
            Err(e) => {
                self.release();
                Reply::error(e)
            }
        }
    }

    fn stop(&mut self) -> Reply {
        self.release();
        Reply::new(Reason::Done, "stopped")
    }
}

fn main() {
    std::process::exit(harness_kit::cli::main::<Desktop>());
}
