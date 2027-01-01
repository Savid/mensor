//! What an agent's program says of itself: whether it is here, new enough and logged in, and with which models it can run.

use std::io::{ErrorKind, PipeReader, Read as _, Write as _, pipe};
use std::os::unix::process::CommandExt as _;
use std::process::Command;
use std::sync::mpsc::{Receiver, channel};
use std::time::{Duration, Instant};

use harness_kit::caller;
use harness_kit::reply::clip;
use rustix::process::{Pid, Signal, WaitId, WaitIdOptions, kill_process_group, waitid};
use serde_json::{Value, json};

use crate::GONE;
use crate::agent::{About, Agent, Model};

/// How long the program may take to answer.
const ANSWER: Duration = Duration::from_secs(10);
/// How often it is looked at meanwhile.
const LOOK: Duration = Duration::from_millis(20);
/// How many bytes of its words are read, and how many of them are passed on.
const MOST: u64 = 64 * 1024;
const WORDS: usize = 1500;
/// How many bytes are read of its list of models, each of which may come with its whole instructions.
const LIST: u64 = 16 * 1024 * 1024;

/// What is known of the program, and why it cannot be used, if it cannot.
pub(crate) fn check(about: &About) -> (Value, Option<String>) {
    let mut facts = json!({"agent": about.name});
    let words = match ask(about.version) {
        Ok((true, words)) => words,
        Ok((false, words)) => {
            let line = about.version.join(" ");
            return (facts, Some(format!("`{line}` failed: {words}")));
        }
        Err(why) => return (facts, Some(why)),
    };
    let Some(version) = version(&words) else {
        let why = format!("{} says of its version: {words}", about.title);
        return (facts, Some(why));
    };
    facts["version"] = json!(version.map(|part| part.to_string()).join("."));
    if version < about.oldest {
        return (facts, Some(format!("this harness needs {}", about.needs())));
    }
    let (logged_in, words) = match ask(about.login) {
        Ok(said) => said,
        Err(why) => return (facts, Some(why)),
    };
    // A model of another provider may need no login.
    facts["logged_in"] = json!(logged_in);
    if !logged_in {
        // Of one that is, they may hold part of a key.
        facts["login"] = json!(words);
    }
    (facts, None)
}

/// The models that `agent`'s program lists, each with at most so many bytes `about` it.
pub(crate) fn models(agent: &dyn Agent) -> Result<Vec<Model>, String> {
    let about = agent.about();
    let none = |why: &str| format!("{} lists no models: {}", about.title, clip(why, WORDS));
    let (_, list, more) = run(about.models, about.asked, LIST).map_err(|why| none(&why))?;
    let mut models = match agent.models(&list) {
        Ok(models) if models.is_empty() => return Err(none("its list is empty")),
        Ok(models) => models,
        Err(_) if list.is_empty() && !more.is_empty() => return Err(none(&more)),
        Err(why) => return Err(none(&why)),
    };
    for model in &mut models {
        model.about = clip(&model.about, WORDS).to_owned();
    }
    Ok(models)
}

/// Runs `argv`: whether it succeeded, and the beginning of what it said.
fn ask(argv: &[&str]) -> Result<(bool, String), String> {
    let (well, words, more) = run(argv, "", MOST)?;
    let words = [words, more].join("\n");
    Ok((well, clip(words.trim(), WORDS).to_owned()))
}

/// The first `most` bytes that come, once there are so many or no more.
fn read(from: PipeReader, most: u64) -> Receiver<String> {
    let (tell, told) = channel();
    std::thread::spawn(move || {
        let mut words = Vec::new();
        let _ = from.take(most).read_to_end(&mut words);
        tell.send(String::from_utf8_lossy(&words).trim().to_owned())
    });
    told
}

/// Runs `argv` with the line `asked` on its input: whether it succeeded, and what it said on its output and as errors,
/// `most` bytes of each. Once this returns, nothing that it started runs, unless that left its group.
fn run(argv: &[&str], asked: &str, most: u64) -> Result<(bool, String, String), String> {
    let (program, rest) = argv.split_first().ok_or("no program")?;
    let failed = |e: std::io::Error| match e.kind() {
        ErrorKind::NotFound => format!("{program} is not in PATH"),
        _ => format!("{program}: {e}"),
    };
    let ((said, output), (warned, errors)) = (pipe().map_err(failed)?, pipe().map_err(failed)?);
    // A pipe holds a line before anybody reads it.
    let (input, mut ask) = pipe().map_err(failed)?;
    ask.write_all(asked.as_bytes()).map_err(failed)?;
    drop(ask);
    let mut child = Command::new(program)
        .args(rest)
        .stdin(input)
        .stdout(output)
        .stderr(errors)
        .process_group(0)
        .spawn()
        .map_err(failed)?;
    let (said, warned) = (read(said, most), read(warned, most));
    let until = Instant::now() + ANSWER;
    let pid = Pid::from_child(&child);
    let (mut words, mut more, mut over) = (None, None, false);
    let well = loop {
        words = words.or_else(|| said.try_recv().ok());
        more = more.or_else(|| warned.try_recv().ok());
        // It stays to be waited for, so its group is no other's yet.
        let how = WaitIdOptions::EXITED | WaitIdOptions::NOWAIT | WaitIdOptions::NOHANG;
        let ended = waitid(WaitId::Pid(pid), how).is_ok_and(|ended| ended.is_some());
        if ended && words.is_some() && more.is_some() || over {
            let _ = kill_process_group(pid, Signal::KILL);
            break child.wait().map_err(failed)?.success();
        }
        over = Instant::now() >= until || caller::wait(LOOK);
    };
    match words.zip(more) {
        Some((words, more)) if !over => Ok((well, words, more)),
        _ if Instant::now() < until => Err(GONE.to_owned()),
        _ => Err(format!(
            "{program} gave no answer within {} s",
            ANSWER.as_secs()
        )),
    }
}

/// The first version in `words`, as in `codex-cli 0.180.0`.
fn version(words: &str) -> Option<[u32; 3]> {
    words.split_whitespace().find_map(|word| {
        let mut parts = word.trim_start_matches('v').splitn(3, '.');
        let mut part = || {
            let part = parts.next()?;
            let end = part.find(|c: char| !c.is_ascii_digit());
            part[..end.unwrap_or(part.len())].parse().ok()
        };
        Some([part()?, part()?, part()?])
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_program_that_is_not_there_is_named() {
        let why = ask(&["no-such-agent", "--version"]).unwrap_err();
        assert_eq!(why, "no-such-agent is not in PATH");
    }

    #[test]
    fn what_a_program_says_and_leaves_running_has_an_end() {
        let (_, words) = ask(&["yes"]).unwrap();
        assert!(words.len() <= WORDS);
        let (well, left) = ask(&["sh", "-c", "sleep 1000 >/dev/null 2>&1 & echo $!"]).unwrap();
        assert!(well);
        let there = || {
            Command::new("kill")
                .args(["-0", &left])
                .output()
                .unwrap()
                .status
        };
        let until = Instant::now() + ANSWER;
        while there().success() {
            assert!(Instant::now() < until, "{left} still runs");
            std::thread::sleep(LOOK);
        }
    }

    #[test]
    fn a_version_is_found_among_other_words() {
        assert_eq!(version("codex-cli 0.180.0"), Some([0, 180, 0]));
        assert_eq!(version("v2.1.90-beta.3 (Some Agent)"), Some([2, 1, 90]));
        assert_eq!(version("error: 12 problems"), None);
    }
}
