//! What an agent's program says of itself: whether it is here, new enough and logged in.

use std::io::{ErrorKind, Read as _, pipe};
use std::os::unix::process::CommandExt as _;
use std::process::{Command, Stdio};
use std::sync::mpsc::channel;
use std::time::{Duration, Instant};

use harness_kit::caller;
use harness_kit::reply::clip;
use rustix::process::{Pid, Signal, WaitId, WaitIdOptions, kill_process_group, waitid};
use serde_json::{Value, json};

use crate::GONE;
use crate::agent::About;

/// How long the program may take to answer.
const ANSWER: Duration = Duration::from_secs(10);
/// How often it is looked at meanwhile.
const LOOK: Duration = Duration::from_millis(20);
/// How many bytes of its words are read, and how many of them are passed on.
const MOST: u64 = 64 * 1024;
const WORDS: usize = 1500;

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

/// Runs `argv`: whether it succeeded, and what it said. Once this returns, nothing that it started runs, unless that left
/// its group.
fn ask(argv: &[&str]) -> Result<(bool, String), String> {
    let (program, rest) = argv.split_first().ok_or("no program")?;
    let failed = |e: std::io::Error| match e.kind() {
        ErrorKind::NotFound => format!("{program} is not in PATH"),
        _ => format!("{program}: {e}"),
    };
    let (said, into) = pipe().map_err(failed)?;
    let mut child = Command::new(program)
        .args(rest)
        .stdin(Stdio::null())
        .stdout(into.try_clone().map_err(failed)?)
        .stderr(into)
        .process_group(0)
        .spawn()
        .map_err(failed)?;
    let (tell, told) = channel();
    std::thread::spawn(move || {
        let mut words = Vec::new();
        let _ = said.take(MOST).read_to_end(&mut words);
        tell.send(words)
    });
    let until = Instant::now() + ANSWER;
    let pid = Pid::from_child(&child);
    let (mut words, mut over) = (None, false);
    let well = loop {
        words = words.or_else(|| told.try_recv().ok());
        // It stays to be waited for, so its group is no other's yet.
        let how = WaitIdOptions::EXITED | WaitIdOptions::NOWAIT | WaitIdOptions::NOHANG;
        let ended = waitid(WaitId::Pid(pid), how).is_ok_and(|ended| ended.is_some());
        if ended && words.is_some() || over {
            let _ = kill_process_group(pid, Signal::KILL);
            break child.wait().map_err(failed)?.success();
        }
        over = Instant::now() >= until || caller::wait(LOOK);
    };
    match words {
        Some(words) if !over => {
            let words = String::from_utf8_lossy(&words);
            Ok((well, clip(words.trim(), WORDS).to_owned()))
        }
        _ if Instant::now() < until => Err(GONE.to_owned()),
        _ => Err(format!(
            "`{}` gave no answer within {} s",
            argv.join(" "),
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
