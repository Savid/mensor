//! Codex: its command line and settings, its [hooks](https://learn.chatgpt.com/docs/hooks.md), what its window shows, and
//! how it takes a message.

use std::path::Path;
use std::time::Duration;

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::agent::{
    About, Agent, Call, Did, Does, Done, Event, Failed, Heard, Model, Setting, Shown, Skip, Start,
    WithHelper, visible,
};
use crate::questions::{Answer, Choice, Kind, Question};
use crate::terminal::Screen;
use crate::thread::Thread;

/// The hooks: Codex's name of each, and the one its settings use for its trust.
const HOOKS: [(&str, &str); 6] = [
    ("UserPromptSubmit", "user_prompt_submit"),
    ("PreToolUse", "pre_tool_use"),
    ("PostToolUse", "post_tool_use"),
    ("Stop", "stop"),
    ("SubagentStart", "subagent_start"),
    ("SubagentStop", "subagent_stop"),
];
/// How long Codex waits for a hook at most, in seconds, and for one that is held, past the time for an answer.
const HOOK_S: u64 = 5;
const HELD_S: u64 = 60;
/// What the row for messages begins with: the second at the effort `ultra`, which may change as it runs.
const MARKS: [char; 2] = ['›', '»'];
/// Its tools to ask its user: one that the call waits for, and one whose answer Codex would hand over later, as a message.
const ASK: [&str; 2] = ["request_user_input", "request_user_input_async"];
/// The tool of Codex's window that starts a thread beside this one, in the same Codex.
const THREAD: &str = "mcp__codex_tui__create_thread";
/// Its question about hooks that its user has not reviewed.
const REVIEW: Skip = Skip {
    // Escape has Codex go on without them, and saves nothing.
    keys: "\\e",
    fact: "hooks_left_out",
    why: "Codex found hooks that its user has not reviewed, of this folder or of the user's own, and runs without them. \
The user can review them by running `codex` there.",
};

pub(crate) const ABOUT: About = About {
    name: "codex",
    title: "Codex",
    oldest: [0, 180, 0],
    version: &["codex", "--version"],
    login: &["codex", "login", "status"],
    models: &["codex", "debug", "models"],
    asked: "",
    listed: "what OpenAI offers this login, or what Codex came with if it could not ask. Only a turn shows whether this account may use one",
    // Ctrl-U: what stands before it on the line, or the line's start. Codex keeps more than 1000 characters as one.
    clear: ("\\x15", 2000),
    options: &[
        Setting {
            name: "model",
            about: "The model: one of `models`, or any that Codex takes.",
        },
        Setting {
            name: "effort",
            about: "How hard the model reasons: one of its `efforts`.",
        },
    ],
    asks: &[Kind::Choice, Kind::Text],
};

#[derive(Debug)]
pub(crate) struct Codex;

impl Agent for Codex {
    fn about(&self) -> &'static About {
        &ABOUT
    }

    /// Its settings count for this start only; all others are the user's.
    fn launch(
        &self,
        thread: &Thread,
        hook: &str,
        held: Duration,
        _file: &Path,
    ) -> Result<Vec<String>, String> {
        let mut settings = hooks(hook, held);
        // What `screen` reads.
        settings.push("tui.terminal_title=[\"activity\",\"run-state\",\"reasoning\"]".to_owned());
        // As Codex would ask of a repository it does not know, and save the answer among the user's settings.
        settings.push(format!(
            "projects={{{}={{trust_level=\"trusted\"}}}}",
            json!(thread.folder)
        ));
        // Nobody is there to answer whether to update, or to go on with another model as a usage limit comes near.
        settings.push("check_for_update_on_startup=false".to_owned());
        settings.push("notice.hide_rate_limit_model_nudge=true".to_owned());
        // Else a command's output would stand in its window like its own words, which `error` reads.
        settings.push("tui.raw_output_mode=false".to_owned());
        if let Some(effort) = thread.options.get("effort") {
            settings.push(format!("model_reasoning_effort={}", json!(effort)));
        }
        // With a server that Codex shares among its sessions, a halt would end others' work, or not end all of this one's.
        let mut argv: Vec<String> = [
            "codex",
            "--dangerously-bypass-approvals-and-sandbox",
            "--no-daemon",
        ]
        .map(str::to_owned)
        .into();
        if let Some(model) = thread.options.get("model") {
            argv.push(format!("--model={model}"));
        }
        for setting in settings {
            argv.extend(["-c".to_owned(), setting]);
        }
        if !thread.id.is_empty() {
            argv.extend(["resume".to_owned(), thread.id.clone()]);
        }
        Ok(argv)
    }

    fn screen(&self, screen: &Screen, typed: bool) -> Shown {
        // The row for messages holds the one typed, which may look like options itself.
        let asks = screen.title.contains("Action Required") || !typed && options(&screen.text);
        if asks && screen.text.contains("› 1. Review hooks") {
            Shown::Skips(REVIEW)
        } else if asks {
            Shown::Asks
        } else if state(&screen.title).0.ends_with("Ready") {
            Shown::Ready
        } else {
            Shown::Busy
        }
    }

    fn entry(&self, text: &str) -> Result<String, String> {
        if visible(text).starts_with(['!', '/']) {
            return Err("Codex takes a message that begins with `!` or `/` as a command to itself, which cannot be followed: begin with a word".to_owned());
        }
        // A space at the end closes the menu that Codex opens for a name after `@` or `$`, where Enter would take its
        // first item. Codex drops the space.
        Ok(format!("{text} "))
    }

    fn row<'a>(&self, screen: &'a Screen) -> &'a str {
        // Messages from before begin so too.
        let mut rows = screen.text.lines().map(str::trim);
        let row = rows.rfind(|row| row.starts_with(MARKS)).unwrap_or_default();
        row.trim_start_matches(MARKS).trim_start()
    }

    fn effort(&self, screen: &Screen) -> Option<String> {
        let effort = state(&screen.title).1?;
        // Said when none is set, and for `none`.
        (effort != "default").then(|| effort.to_owned())
    }

    /// Those that Codex's own picker shows, in its order.
    fn models(&self, words: &str) -> Result<Vec<Model>, String> {
        let list = words.lines().find_map(|line| {
            let line: Value = serde_json::from_str(line).ok()?;
            line["models"].as_array().cloned()
        });
        let mut list = list.ok_or(words)?;
        list.retain(|model| model["visibility"] == "list");
        list.sort_by_key(|model| model["priority"].as_i64());
        let models = list.iter().filter_map(|model| {
            let efforts = model["supported_reasoning_levels"].as_array();
            let efforts = efforts.into_iter().flatten();
            Some(Model {
                name: text(model, "slug")?,
                about: text(model, "description").unwrap_or_default(),
                efforts: efforts.filter_map(|level| text(level, "effort")).collect(),
                effort: text(model, "default_reasoning_level"),
            })
        });
        Ok(models.collect())
    }

    /// Among what came after the last message, which is above the row for the next. Codex has an empty row before and after
    /// each thing it shows, and sets in all that a command printed. Of that only the rest of a row too long for the window
    /// begins at its edge, right under that row.
    fn error(&self, screen: &Screen) -> Option<Failed> {
        let rows: Vec<_> = screen.whole.lines().collect();
        let last = rows.iter().rposition(|row| row.starts_with(MARKS))?;
        let since = rows[..last].iter().rposition(|row| row.starts_with(MARKS));
        let rows = &rows[since.unwrap_or(0)..last];
        let mut pairs = rows.windows(2);
        let at = pairs.rposition(|two| two[0].is_empty() && two[1].starts_with('■'))?;
        let rows = rows[at + 1..].iter().take_while(|row| !row.is_empty());
        let rows: Vec<_> = rows.map(|row| row.trim()).collect();
        let why = rows.join("\n").trim_start_matches(['■', ' ']).to_owned();
        // `try again at 3:45 PM`, or `try again later`.
        let limit = why.strip_prefix("You’ve hit your usage limit").map(|more| {
            let when = more.rsplit_once("again").unwrap_or_default().1;
            when.to_owned()
        });
        Some(Failed { why, limit })
    }

    fn hear(&self, mut said: Value) -> Option<Heard> {
        let mut take = |name: &str| said.get_mut(name).map(Value::take).unwrap_or_default();
        let (mut input, result) = (take("tool_input"), take("tool_response"));
        let text = |name: &str| text(&said, name).unwrap_or_default();
        let (id, tool) = (text("tool_use_id"), text("tool_name"));
        let hook = text("hook_event_name");
        let event = match hook.as_str() {
            "UserPromptSubmit" => Event::Prompt(text("prompt")),
            "SubagentStart" => Event::Starts,
            "PreToolUse" if let Some(asks) = asks(&tool, &input) => Event::Asks(asks),
            "PreToolUse" => {
                let (does, subject) = does(&tool, &input);
                let files = match does {
                    Does::Change => files(input["command"].as_str().unwrap_or_default()),
                    _ => Vec::new(),
                };
                let starts = is(&tool, "spawn_agent").then(|| start(&id, &input, &Value::Null));
                if input["message"].as_str().is_some_and(encrypted) {
                    input["message"] = json!("(encrypted by Codex)");
                }
                Event::Step(Call {
                    id,
                    does,
                    subject,
                    files,
                    tool,
                    input,
                    more: None,
                    starts,
                })
            }
            "PostToolUse" => Event::Stepped(Done {
                does: does(&tool, &input).0,
                did: did(&id, &tool, &input, &result),
                left: None,
                id,
                tool,
                result,
                more: None,
                failed: false,
            }),
            "Stop" | "SubagentStop" => Event::Over {
                reply: text("last_assistant_message"),
                // A thread that Codex's window started has nobody to report to.
                reports: hook == "SubagentStop",
                left: None,
            },
            _ => return None,
        };
        Some(Heard {
            session: text("session_id"),
            helper: Some(text("agent_id")).filter(|id| !id.is_empty()),
            kind: text("agent_type"),
            silent: false,
            turn: text("turn_id"),
            model: Some(text("model")).filter(|model| !model.is_empty()),
            effort: None,
            event,
        })
    }

    /// Codex's hook cannot answer its tool. But it can refuse the call, and the model is given why.
    fn deliver(&self, said: &Value, answer: &Answer) -> String {
        let why = match answer {
            Ok(answers) => {
                let asked = asks(ASK[0], &said["tool_input"]).unwrap_or_default();
                let answers = asked.iter().zip(answers);
                let answers = answers.map(|(asked, answer)| format!("\n{} {answer}", asked.text));
                format!(
                    "this is no error, it was answered:{}",
                    answers.collect::<String>()
                )
            }
            Err(why) => format!("there is no answer: {why}"),
        };
        json!({"hookSpecificOutput": {
            "hookEventName": "PreToolUse",
            "permissionDecision": "deny",
            "permissionDecisionReason": why,
        }})
        .to_string()
    }

    /// A name is a path, and a short one goes on from the caller's.
    fn helper_name(&self, caller: Option<&str>, target: &str) -> String {
        format!("{}/{target}", caller.unwrap_or("/root"))
    }
}

/// Codex's settings to run `command` at each hook, which may be held for `held` before a tool call. It runs only a hook
/// whose hash its settings trust, so they hold the hash of this one, as Codex 0.180 makes it. Were it made otherwise, no
/// hook would run.
fn hooks(command: &str, held: Duration) -> Vec<String> {
    let mut settings = Vec::new();
    let mut trust = Vec::new();
    for (event, label) in HOOKS {
        let timeout = match event {
            "PreToolUse" => held.as_secs() + HELD_S,
            _ => HOOK_S,
        };
        let hook =
            json!({"type": "command", "command": command, "timeout": timeout, "async": false});
        // serde_json writes an object's keys in order, as Codex does before it hashes.
        let known = json!({"event_name": label, "hooks": [hook]}).to_string();
        let hash = Sha256::digest(known.as_bytes());
        settings.push(format!(
            "hooks.{event}=[{{hooks=[{{type=\"command\",command={},timeout={timeout}}}]}}]",
            json!(command)
        ));
        trust.push(format!(
            "\"/<session-flags>/config.toml:{label}:0:0\"={{trusted_hash=\"sha256:{hash:x}\"}}"
        ));
    }
    settings.push(format!("hooks.state={{{}}}", trust.join(",")));
    settings
}

/// What the window's `title` says that it does, and at which effort.
fn state(title: &str) -> (&str, Option<&str>) {
    let parts = title.rsplit_once(" | ");
    parts.map_or((title, None), |(does, effort)| (does, Some(effort)))
}

/// Whether options to choose from stand where a message is typed otherwise.
fn options(text: &str) -> bool {
    // The one that Enter takes begins as that row does, and is the last to do so: messages from before do too.
    let rows: Vec<&str> = text.lines().map(str::trim_start).collect();
    let options = || {
        let at = rows.iter().rposition(|row| row.starts_with(MARKS))?;
        let (number, _) = rows[at].strip_prefix("› ")?.split_once(". ")?;
        let number: usize = number.parse().ok()?;
        let is = |row: &&str, number: usize| row.starts_with(&format!("{number}. "));
        let next = rows[at..].iter().any(|row| is(row, number + 1));
        let before = number > 1 && rows[..at].iter().any(|row| is(row, number - 1));
        Some(next || before)
    };
    options() == Some(true)
}

/// What a call of `tool` does, and to what, as far as that is known.
fn does(tool: &str, input: &Value) -> (Does, String) {
    let command = input["command"].as_str().unwrap_or_default();
    if let Some(name) = tool.strip_prefix("mcp__") {
        let does = if tool == THREAD {
            Does::Helper {
                with_helper: Some(WithHelper::Start),
            }
        } else {
            Does::Tool
        };
        return (does, name.replacen("__", " ", 1));
    }
    if tool == "Bash" {
        return (Does::Command, command.to_owned());
    }
    if tool == "apply_patch" {
        return (Does::Change, String::new());
    }
    let groups = ["collaboration", "multi_agent_v1"];
    if tool != "spawn_agent" && !groups.iter().any(|group| tool.starts_with(group)) {
        return (Does::Other, String::new());
    }
    let named = text(input, "task_name").or(text(input, "target"));
    let all = [
        ("spawn_agent", WithHelper::Start),
        ("send_message", WithHelper::Tell),
        ("send_input", WithHelper::Tell),
        ("followup_task", WithHelper::Tell),
        ("wait_agent", WithHelper::Wait),
        ("interrupt_agent", WithHelper::Stop),
        ("stop_agent", WithHelper::Stop),
        ("close_agent", WithHelper::Stop),
        ("list_agents", WithHelper::Look),
    ];
    let its = all.into_iter().find(|(name, _)| is(tool, name));
    let with_helper = its.map(|(_, what)| what);
    (Does::Helper { with_helper }, named.unwrap_or_default())
}

/// The files that a patch names, by the lines that Codex takes for that.
fn files(patch: &str) -> Vec<String> {
    let mut updates = false;
    let files = patch.lines().filter_map(|line| {
        // Among the changes to a file, a space at the start makes it one of that file's own lines.
        let line = if updates {
            line.trim_end()
        } else {
            line.trim()
        };
        let (what, file) = line.strip_prefix("*** ")?.split_once(": ")?;
        match what {
            "Add File" | "Delete File" => updates = false,
            "Update File" => updates = true,
            "Move to" => {}
            _ => return None,
        }
        Some(file.to_owned())
    });
    files.collect()
}

/// What a call of `tool` asks the user, if it does.
fn asks(tool: &str, input: &Value) -> Option<Vec<Question>> {
    let asked = input["questions"]
        .as_array()
        .filter(|_| ASK.iter().any(|name| is(tool, name)))?;
    let choice = |option: &Value| Choice {
        label: text(option, "label")
            .or(option.as_str().map(str::to_owned))
            .unwrap_or_default(),
        about: text(option, "description").unwrap_or_default(),
    };
    let asked = asked.iter().map(|asked| {
        let choices = asked["options"].as_array().into_iter().flatten();
        let choices: Vec<_> = choices.map(choice).collect();
        Question {
            kind: if choices.is_empty() {
                Kind::Text
            } else {
                Kind::Choice
            },
            text: text(asked, "question")
                .or(text(asked, "title"))
                .unwrap_or_default(),
            choices,
            many: false,
            cut: false,
        }
    });
    Some(asked.collect()).filter(|asked: &Vec<_>| !asked.is_empty())
}

/// What the call `id` of `tool` did to a helper, by its `answer`. A call that failed has none.
fn did(id: &str, tool: &str, input: &Value, answer: &Value) -> Option<Did> {
    let ends = ["interrupt_agent", "stop_agent", "close_agent"];
    if ends.iter().any(|name| is(tool, name)) {
        return text(input, "target").map(Did::Interrupted);
    }
    let mut start = if tool == THREAD || is(tool, "spawn_agent") {
        start(id, input, &inner(answer))
    } else {
        return None;
    };
    if tool == THREAD {
        start.name = start.name.or(text(input, "title"));
        start.task = text(input, "prompt");
    }
    Some(Did::Started(start))
}

/// What the call `id` tells of the helper it starts.
fn start(id: &str, input: &Value, answer: &Value) -> Start {
    Start {
        helper: text(answer, "agent_id").or(text(answer, "threadId")),
        name: text(answer, "task_name").or(text(answer, "nickname")),
        task: text(input, "message").filter(|text| !encrypted(text)),
        // Those that a script of its model makes may, whose ids begin otherwise than the model's own.
        outlasts: !id.starts_with("call_"),
        over: None,
    }
}

/// Whether `tool` is Codex's own of that `name`, which comes after that of its group.
fn is(tool: &str, name: &str) -> bool {
    tool.ends_with(name) && !tool.starts_with("mcp__")
}

/// Whether `text` is what a helper wrote to another, which Codex encrypts: it says nothing to anybody else.
fn encrypted(text: &str) -> bool {
    text.starts_with("gAAAA")
}

/// What a tool answered: JSON in a text, which an MCP server's answer holds.
fn inner(answer: &Value) -> Value {
    let text = answer["content"][0]["text"].as_str().or(answer.as_str());
    text.map_or_else(
        || answer.clone(),
        |text| serde_json::from_str(text).unwrap_or_default(),
    )
}

fn text(from: &Value, name: &str) -> Option<String> {
    from[name].as_str().map(str::to_owned)
}
