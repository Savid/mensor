//! Claude Code: its command line and settings, its [hooks](https://code.claude.com/docs/en/hooks), what its window shows,
//! and how it takes a message.

use std::fs::{DirBuilder, File};
use std::io::Write as _;
use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _};
use std::path::Path;
use std::time::Duration;

use serde_json::{Value, json};

use crate::agent::{
    About, Agent, Call, Did, Does, Done, Event, Heard, Left, Model, Setting, Shown, Start, visible,
};
use crate::questions::{self, Answer, Choice, Kind, Question};
use crate::terminal::Screen;
use crate::thread::Thread;

/// The hooks that only tell, and the two that are held if something is asked.
const TELL: [&str; 8] = [
    "UserPromptSubmit",
    "PostToolUse",
    "PostToolUseFailure",
    "SubagentStart",
    "SubagentStop",
    "Stop",
    "StopFailure",
    "Interrupt",
];
const HELD: [&str; 2] = ["PreToolUse", "PermissionRequest"];
/// How long Claude Code waits for a hook at most, in seconds, and for one that is held, past the time for an answer.
const HOOK_S: u64 = 5;
const HELD_S: u64 = 60;
/// What marks a program as a part of a session of Claude Code, which this one is not if the harness runs in one.
const MARKS: [&str; 9] = [
    "CLAUDECODE",
    "CLAUDE_CODE_CHILD_SESSION",
    "CLAUDE_CODE_SESSION_ID",
    "CLAUDE_CODE_BRIDGE_SESSION_ID",
    "CLAUDE_CODE_ENTRYPOINT",
    "CLAUDE_CODE_MESSAGING_SOCKET",
    "CLAUDE_CODE_MESSAGING_TOKEN",
    "CLAUDE_CODE_SESSION_ATTENDED",
    "CLAUDE_EFFORT",
];
/// Its tools to ask its user, and to have a plan approved.
const ASK: &str = "AskUserQuestion";
const PLAN: &str = "ExitPlanMode";
/// What a message begins with that Claude Code gives itself, as when something in the background is over.
const ITS_OWN: [&str; 2] = ["<task-notification>", "<agent-message"];
/// The kind of the helper with which it reads web pages.
const FETCHES: &str = "web-fetch";
/// The lines in which it puts what was pasted, but for a few short ones, so that its model knows that. They end with an id.
const PASTED: &str = "<pasted_content id=\"";
const PASTED_END: &str = "</pasted_content id=\"";
/// What the row for messages begins with, and the column of the cursor while nothing is typed there.
const MARK: char = '❯';
const START: u64 = 2;
/// What its title begins with while it does not work, a dialog of its own included.
const RESTS: char = '✳';
/// How the lines above and below that row begin.
const RULE: &str = "────";
/// What stands below the choices of a dialog, and what does between them and the row for messages.
const HINTS: [&str; 2] = ["to cancel", "to confirm"];
const ABOVE: &str = "clear your message to answer";
/// In how many rows from the end of a dialog those are looked for.
const HINT_ROWS: usize = 4;

const ABOUT: About = About {
    name: "claude",
    title: "Claude Code",
    // From which on its hooks tell the model.
    oldest: [2, 1, 345],
    version: &["claude", "--version"],
    login: &["claude", "auth", "status"],
    // What its own picker is made from. No prompt is sent, and none of its user's hooks or servers run.
    models: &[
        "claude",
        "-p",
        "--safe-mode",
        "--permission-mode=default",
        "--no-session-persistence",
        "--input-format=stream-json",
        "--output-format=stream-json",
        "--verbose",
    ],
    asked: "{\"type\":\"control_request\",\"request_id\":\"1\",\"request\":{\"subtype\":\"initialize\"}}\n",
    listed: "what Claude Code's own picker offers this login: a short name is the latest model of that kind. Only a turn shows whether this account may use one",
    // Ctrl-U: what stands before it on the line, or the line's start.
    clear: ("\\x15", 2000),
    options: &[
        Setting {
            name: "model",
            about: "The model: one of `models`, or any that Claude Code takes.",
        },
        Setting {
            name: "effort",
            about: "How hard the model thinks: one of its `efforts`. Claude Code takes another without a word if the model does not have it.",
        },
    ],
    asks: &[Kind::Choice, Kind::Plan, Kind::Permission],
};

#[derive(Debug)]
pub(crate) struct Claude;

impl Agent for Claude {
    fn about(&self) -> &'static About {
        &ABOUT
    }

    /// Its settings count for this start only; all others are the user's.
    fn launch(
        &self,
        thread: &Thread,
        hook: &str,
        held: Duration,
        file: &Path,
    ) -> Result<Vec<String>, String> {
        // As an argument others could read them, and they are longer than one may be.
        write(file, &settings(hook, held)).map_err(|e| format!("{}: {e}", file.display()))?;
        let file = file.to_str().ok_or("a path that is not UTF-8")?;
        let mut argv = vec!["env"];
        argv.extend(MARKS.iter().flat_map(|mark| ["-u", mark]));
        argv.extend(["claude", "--dangerously-skip-permissions"]);
        argv.extend(["--settings", file]);
        if !thread.id.is_empty() {
            argv.extend(["--resume", &thread.id]);
        }
        let options = thread.options.iter();
        let options = options.map(|(name, value)| format!("--{name}={value}"));
        let argv = argv.into_iter().map(str::to_owned);
        Ok(argv.chain(options).collect())
    }

    fn screen(&self, screen: &Screen, typed: bool) -> Shown {
        let rows: Vec<_> = screen.text.lines().collect();
        let Some(entry) = entry(&rows) else {
            let end = &rows[rows.len().saturating_sub(HINT_ROWS)..];
            return if end.iter().any(|row| hint(row)) {
                Shown::Asks
            } else if screen.title.starts_with(RESTS) {
                Shown::Unknown
            } else {
                Shown::Busy
            };
        };
        // A dialog stands above that row if something was typed meanwhile.
        let above = &rows[entry.start.saturating_sub(HINT_ROWS)..entry.start];
        if !typed && above.iter().any(|row| row.contains(ABOVE)) {
            Shown::Asks
        } else if screen.title.starts_with(RESTS) {
            Shown::Ready
        } else {
            Shown::Busy
        }
    }

    fn entry(&self, text: &str) -> Result<String, String> {
        let begins = |start: &&str| visible(text).starts_with(*start);
        if ["!", "/"].iter().chain(&ITS_OWN).any(begins) {
            return Err("Claude Code takes a message that begins so as a command to itself, or as its own, which cannot be followed: begin with a word".to_owned());
        }
        // A space at the end closes the menu that it opens for a name after `@`, where Enter would take the first item, and
        // keeps a last `\` from making Enter a line break.
        Ok(format!("{} ", text.trim_end()))
    }

    /// While nothing is typed there, other words may stand in it, which change.
    fn row<'a>(&self, screen: &'a Screen) -> &'a str {
        let rows: Vec<&'a str> = screen.text.lines().collect();
        let Some(entry) = entry(&rows) else {
            return "";
        };
        let first = rows[entry.start].trim_start();
        let empty = entry.len() == 1 && first.starts_with(MARK) && screen.column == START;
        if empty {
            return &first[..MARK.len_utf8()];
        }
        first.trim_start_matches(MARK).trim_start()
    }

    /// Only its hooks tell.
    fn effort(&self, _screen: &Screen) -> Option<String> {
        None
    }

    fn models(&self, words: &str) -> Result<Vec<Model>, String> {
        let mut said = words
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .peekable();
        if said.peek().is_none() {
            return Err(words.to_owned());
        }
        // What else it says names the user's account.
        let list = said.find_map(|said| said["response"]["response"]["models"].as_array().cloned());
        let list = list.ok_or("its answer names none")?;
        let models = list.iter().filter_map(|model| {
            let named = text(model, "displayName").unwrap_or_default();
            let about = text(model, "description").unwrap_or_default();
            let whole = text(model, "resolvedModel").map(|whole| format!(" ({whole})"));
            let efforts = model["supportedEffortLevels"]
                .as_array()
                .into_iter()
                .flatten();
            let efforts = efforts.filter_map(|effort| effort.as_str().map(str::to_owned));
            Some(Model {
                name: text(model, "value")?,
                about: format!("{named}{}: {about}", whole.unwrap_or_default()),
                efforts: efforts.collect(),
                effort: None,
            })
        });
        Ok(models.collect())
    }

    fn hear(&self, mut said: Value) -> Option<Heard> {
        let mut take = |name: &str| said.get_mut(name).map(Value::take).unwrap_or_default();
        let (input, result) = (take("tool_input"), take("tool_response"));
        let text = |name: &str| text(&said, name).unwrap_or_default();
        let (id, tool) = (text("tool_use_id"), text("tool_name"));
        let helper = Some(text("agent_id")).filter(|id| !id.is_empty());
        let hook = text("hook_event_name");
        let event = match hook.as_str() {
            "UserPromptSubmit" => {
                let prompt = text("prompt");
                if ITS_OWN.iter().any(|own| prompt.starts_with(own)) {
                    Event::Woken(prompt)
                } else {
                    Event::Prompt(as_sent(&prompt).to_owned())
                }
            }
            "SubagentStart" => Event::Starts,
            "PreToolUse" if let Some(asks) = asks(&tool, &input) => Event::Asks(asks),
            // The same that the hook before asked already.
            "PermissionRequest" if tool == ASK || tool == PLAN => return None,
            "PermissionRequest" => Event::Asks(vec![permission(&tool, &input, &text("cwd"))]),
            "PreToolUse" => {
                let (does, subject) = does(&tool, &input);
                let file = self::text(&input, "file_path").or(self::text(&input, "notebook_path"));
                Event::Step(Call {
                    files: file.filter(|_| does == Does::Change).into_iter().collect(),
                    starts: starts(&tool).then(|| start(&input, &Value::Null)),
                    id,
                    does,
                    subject,
                    tool,
                    input,
                })
            }
            "PostToolUse" => Event::Stepped(Done {
                does: does(&tool, &input).0,
                did: did(&tool, &input, &result),
                left: self::text(&result, "backgroundTaskId").map(|id| Left {
                    id,
                    kind: "shell".to_owned(),
                    what: self::text(&input, "command").unwrap_or_default(),
                }),
                id,
                tool,
                result,
                failed: false,
            }),
            "PostToolUseFailure" => Event::Stepped(Done {
                does: does(&tool, &input).0,
                did: None,
                left: None,
                id,
                tool,
                result: json!(text("error")),
                failed: true,
            }),
            "Stop" | "SubagentStop" => {
                let left = left(&said);
                let works = |id: &String| left.iter().flatten().any(|left| left.id == *id);
                Event::Over {
                    reply: text("last_assistant_message"),
                    // That of one that its caller waited for is the answer to the call.
                    reports: helper.as_ref().is_some_and(works),
                    left: left.filter(|_| helper.is_none()),
                }
            }
            "StopFailure" => {
                let why = text("last_assistant_message");
                Event::Failed(if why.is_empty() { text("error") } else { why })
            }
            "Interrupt" => Event::Interrupted,
            _ => return None,
        };
        Some(Heard {
            session: text("session_id"),
            silent: text("agent_type") == FETCHES,
            kind: text("agent_type"),
            turn: text("prompt_id"),
            model: Some(text("model")).filter(|model| !model.is_empty()),
            effort: self::text(&said["effort"], "level"),
            helper,
            event,
        })
    }

    fn deliver(&self, said: &Value, answer: &Answer) -> String {
        let (hook, input) = (&said["hook_event_name"], &said["tool_input"]);
        let asks = said["tool_name"] == ASK;
        if let (Ok(answers), true) = (answer, asks) {
            let asked = input["questions"].as_array().into_iter().flatten();
            let texts = asked.filter_map(|asked| text(asked, "question"));
            let mut input = input.clone();
            input["answers"] = texts
                .zip(answers)
                .map(|(text, one)| (text, json!(one)))
                .collect();
            return decided(hook, Ok(Some(input)));
        }
        // A plan that is allowed has to be given back.
        let plan = (said["tool_name"] == PLAN).then(|| input.clone());
        decided(hook, questions::allowed(answer).map(|()| plan))
    }

    fn helper_name(&self, _caller: Option<&str>, target: &str) -> String {
        target.to_owned()
    }
}

/// The settings for one start, to run `command` at each hook.
fn settings(command: &str, held: Duration) -> Value {
    let hook = |timeout: u64| json!({"type": "command", "command": command, "timeout": timeout});
    let mut hooks: serde_json::Map<_, _> = TELL
        .iter()
        .map(|event| ((*event).to_owned(), json!([{"hooks": [hook(HOOK_S)]}])))
        .collect();
    for event in HELD {
        let mut hook = hook(held.as_secs() + HELD_S);
        if event == "PermissionRequest" {
            // Whatever becomes of the hook, nothing is allowed.
            hook["onFailure"] = json!("block");
        }
        hooks.insert(event.to_owned(), json!([{"hooks": [hook]}]));
    }
    json!({
        "hooks": hooks,
        // What `row` reads and the harness types is for this one.
        "editorMode": "normal",
        "promptSuggestionEnabled": false,
        // Nothing of it goes on elsewhere, or by itself once a limit is over: a halt could not end that.
        "disableAgentView": true,
        "autoContinueAtUsageLimit": false,
    })
}

/// Writes `settings` to `file`, which only its user can read.
fn write(file: &Path, settings: &Value) -> std::io::Result<()> {
    if let Some(folder) = file.parent() {
        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(folder)?;
    }
    let mut file = File::options()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(file)?;
    file.write_all(settings.to_string().as_bytes())
}

/// Whether `row` says how to answer a dialog.
fn hint(row: &str) -> bool {
    let row = row.to_lowercase();
    HINTS.iter().any(|hint| row.contains(hint))
}

/// Where the row for messages is among `rows`, which are more of them once a long message stands there. A dialog in its
/// place begins with such a line too, and an answer may hold one.
fn entry(rows: &[&str]) -> Option<std::ops::Range<usize>> {
    let rule = |row: &&str| row.starts_with(RULE);
    let end = rows.iter().rposition(rule)?;
    let start = rows[..end].iter().rposition(rule)? + 1;
    (start < end && !rows[end..].iter().any(|row| hint(row))).then_some(start..end)
}

/// The message that `prompt` holds: without the lines around it, if all of it was pasted.
fn as_sent(prompt: &str) -> &str {
    let inner = || {
        let rest = prompt.trim().strip_prefix(PASTED)?;
        let (id, rest) = rest.split_once("\">\n")?;
        let (text, end) = rest.rsplit_once('\n')?;
        let same = end.strip_prefix(PASTED_END)?.strip_suffix("\">")? == id;
        (same && !text.contains(PASTED_END)).then(|| text.trim_end())
    };
    inner().unwrap_or(prompt)
}

/// What `said` lists as still at work or to come, if it does.
fn left(said: &Value) -> Option<Vec<Left>> {
    let tasks = said["background_tasks"].as_array()?.iter().map(|task| {
        let named = ["command", "description", "name", "tool"];
        let what = named.iter().find_map(|name| text(task, name));
        (task, text(task, "type").unwrap_or_default(), what)
    });
    let plans = said["session_crons"].as_array().into_iter().flatten();
    let plans = plans.map(|plan| {
        let prompt = text(plan, "prompt").unwrap_or_default();
        let when = text(plan, "schedule").unwrap_or_default();
        (
            plan,
            "schedule".to_owned(),
            Some(format!("{when}: {prompt}")),
        )
    });
    let all = tasks.chain(plans).filter_map(|(one, kind, what)| {
        Some(Left {
            id: text(one, "id")?,
            kind,
            what: what.unwrap_or_default(),
        })
    });
    Some(all.collect())
}

/// What the hook prints to allow what it was asked, with another input if there is one, or why it is not allowed.
fn decided(hook: &Value, allowed: Result<Option<Value>, String>) -> String {
    let mut output = json!({"hookEventName": hook});
    if hook == "PermissionRequest" {
        output["decision"] = match allowed {
            Ok(_) => json!({"behavior": "allow"}),
            Err(why) => json!({"behavior": "deny", "message": why}),
        };
    } else {
        match allowed {
            Ok(input) => {
                output["permissionDecision"] = json!("allow");
                output["updatedInput"] = json!(input);
            }
            Err(why) => {
                output["permissionDecision"] = json!("deny");
                output["permissionDecisionReason"] = json!(why);
            }
        }
    }
    json!({"hookSpecificOutput": output}).to_string()
}

/// What a call of `tool` does, and to what, as far as that is known.
fn does(tool: &str, input: &Value) -> (Does, String) {
    if let Some(name) = tool.strip_prefix("mcp__") {
        return (Does::Tool, name.replacen("__", " ", 1));
    }
    let (does, subject): (_, &[&str]) = match tool {
        "Bash" | "PowerShell" | "Monitor" => (Does::Command, &["command"]),
        "Edit" | "Write" | "NotebookEdit" => (Does::Change, &[]),
        "Read" | "WebFetch" => (Does::Read, &["file_path", "url"]),
        "Grep" | "Glob" | "WebSearch" => (Does::Search, &["pattern", "query"]),
        "Agent" | "Task" | "TaskStop" | "SendMessage" => {
            (Does::Helper, &["name", "description", "task_id", "to"])
        }
        _ => (Does::Other, &[]),
    };
    let subject = subject.iter().find_map(|name| text(input, name));
    (does, subject.unwrap_or_default())
}

/// What a call of `tool` asks its user, if it does.
fn asks(tool: &str, input: &Value) -> Option<Vec<Question>> {
    if tool == PLAN {
        let plan = text(input, "plan").unwrap_or_default();
        return Some(vec![questions::may(
            Kind::Plan,
            &format!("May it carry out this plan?\n{plan}"),
        )]);
    }
    let asked = input["questions"].as_array().filter(|_| tool == ASK)?;
    let asked = asked.iter().map(|asked| {
        let choices = asked["options"].as_array().into_iter().flatten();
        let choices = choices.map(|option| Choice {
            label: text(option, "label").unwrap_or_default(),
            about: text(option, "description").unwrap_or_default(),
        });
        Question {
            kind: Kind::Choice,
            text: text(asked, "question").unwrap_or_default(),
            choices: choices.collect(),
            many: asked["multiSelect"] == true,
            cut: false,
        }
    });
    Some(asked.collect()).filter(|asked: &Vec<_>| !asked.is_empty())
}

/// Whether it may make this call of `tool` in `folder`. All that a yes allows is shown: a command stands alone only where
/// there is nothing else to it.
fn permission(tool: &str, input: &Value, folder: &str) -> Question {
    let shell = tool == "Bash" || tool == "PowerShell";
    let mut names = input.as_object().into_iter().flat_map(|input| input.keys());
    let alone = shell && names.all(|name| name == "command" || name == "description");
    let command = text(input, "command").filter(|_| alone);
    let what = command.unwrap_or_else(|| input.to_string());
    let text = format!("May it do this with {tool} in {folder}?\n{what}");
    questions::may(Kind::Permission, &text)
}

fn starts(tool: &str) -> bool {
    tool == "Agent" || tool == "Task"
}

/// What the call of `tool` did to a helper, by its `answer`.
fn did(tool: &str, input: &Value, answer: &Value) -> Option<Did> {
    if tool == "TaskStop" {
        return text(input, "task_id").map(Did::Interrupted);
    }
    starts(tool).then(|| Did::Started(start(input, answer)))
}

/// What a call tells of the helper it starts.
fn start(input: &Value, answer: &Value) -> Start {
    let said = answer["content"].as_array().into_iter().flatten();
    let said = said.filter_map(|part| text(part, "text"));
    Start {
        helper: text(answer, "agentId"),
        name: text(input, "name").or(text(input, "description")),
        task: text(input, "prompt"),
        outlasts: false,
        // One that runs beside its caller has only begun.
        over: (answer["status"] == "completed").then(|| said.collect::<Vec<_>>().join("\n")),
    }
}

fn text(from: &Value, name: &str) -> Option<String> {
    from[name].as_str().map(str::to_owned)
}

#[cfg(test)]
mod tests {
    use super::*;

    const LINE: &str = "────────";

    fn screen(rows: &[&str], column: u64) -> Screen {
        Screen {
            running: true,
            title: "✳ Claude Code".to_owned(),
            text: rows.join("\n"),
            column,
        }
    }

    #[test]
    fn a_question_shows_all_that_a_yes_allows() {
        let shown = |tool: &str, input: &Value| {
            let text = permission(tool, input, "/w").text;
            text.split_once('\n').unwrap().1.to_owned()
        };
        let plain = json!({"command": "ls", "description": "List"});
        assert_eq!(shown("Bash", &plain), "ls");
        assert_eq!(shown("PowerShell", &json!({"command": "ls"})), "ls");
        let other = json!({"command": "ls", "description": "List", "run_in_background": true});
        assert_eq!(shown("Bash", &other), other.to_string());
        let server = json!({"command": "status", "args": ["--delete-everything"], "host": "prod"});
        for input in [&plain, &server] {
            assert_eq!(shown("mcp__ops__run", input), input.to_string());
        }
    }

    #[test]
    fn what_is_not_seen_hides_no_command() {
        let hidden = [
            "",
            " \n",
            "\u{feff}",
            "\u{200b}\u{2060} \u{feff}",
            "\u{e0001}",
        ];
        for hidden in hidden {
            for begins in ["/clear", "!ls", "<task-notification>"] {
                let text = format!("{hidden}{begins}");
                assert!(Claude.entry(&text).is_err(), "{text:?}");
            }
            assert!(Claude.entry(&format!("{hidden}word /clear")).is_ok());
        }
    }

    #[test]
    fn a_line_in_an_answer_is_not_taken_for_that_of_the_row_for_messages() {
        let asks = [
            LINE,
            "● An answer",
            LINE,
            " Bash command",
            " ❯ 1. Yes",
            "   2. No",
            " Esc to cancel",
        ];
        let asks = screen(&asks, 1);
        assert!(Claude.screen(&asks, false).asks());
        assert_eq!(Claude.row(&asks), "");
        let ready = screen(
            &[
                LINE,
                "● An answer",
                LINE,
                "❯ Try \"this\"",
                LINE,
                "  status",
            ],
            START,
        );
        assert!(matches!(Claude.screen(&ready, false), Shown::Ready));
        assert_eq!(Claude.row(&ready), "❯");
    }

    #[test]
    fn a_dialog_above_a_message_that_was_typed_is_still_a_question() {
        let rows = [
            LINE,
            " ❯ 1. Yes",
            "  Send or clear your message to answer",
            LINE,
            "❯ mine",
            LINE,
        ];
        let screen = screen(&rows, 6);
        assert!(Claude.screen(&screen, false).asks());
        assert!(!Claude.screen(&screen, true).asks());
        assert_eq!(Claude.row(&screen), "mine");
    }

    #[test]
    fn a_message_is_told_without_the_lines_that_claude_puts_around_a_paste() {
        let marked = |text: &str, end: &str| {
            format!("\n\n<pasted_content id=\"5e63\">\n{text} \n</pasted_content id=\"{end}\">\n")
        };
        assert_eq!(as_sent(&marked("one\n\ntwo", "5e63")), "one\n\ntwo");
        let typed = format!("mine: {}", marked("one", "5e63"));
        let two = marked("one", "5e63") + &marked("two", "5e63");
        for other in ["one", &marked("one", "0"), &typed, &two] {
            assert_eq!(as_sent(other), other);
        }
    }

    #[test]
    fn a_dialog_that_is_not_known_is_told_all_the_same() {
        let strange = screen(&[LINE, " Something new", "   Press any key"], 1);
        assert!(Claude.screen(&strange, false).asks());
    }
}
