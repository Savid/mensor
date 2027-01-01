//! What an agent's program says of itself: whether it is here, new enough and logged in.

use std::io::{ErrorKind, Read as _, pipe};
use std::process::{Command, Stdio};
use std::sync::mpsc::channel;
use std::time::Duration;

use harness_kit::reply::clip;
use serde_json::{Value, json};

use crate::agent::About;

/// How long the program may take to answer.
const ANSWER: Duration = Duration::from_secs(10);
/// How many bytes of its words are passed on.
const WORDS: usize = 1500;

/// What is known of the program, and why it cannot be used, if it cannot.
pub(crate) fn check(about: &About) -> (Value, Option<String>) {
    let mut facts = json!({"agent": about.name});
    let words = match ask(about.version) {
        Ok((_, words)) => words,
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

/// Runs `argv`: whether it succeeded, and what it said.
fn ask(argv: &[&str]) -> Result<(bool, String), String> {
    let (program, rest) = argv.split_first().ok_or("no program")?;
    let failed = |e: std::io::Error| match e.kind() {
        ErrorKind::NotFound => format!("{program} is not in PATH"),
        _ => format!("{program}: {e}"),
    };
    let (mut said, into) = pipe().map_err(failed)?;
    let mut child = Command::new(program)
        .args(rest)
        .stdin(Stdio::null())
        .stdout(into.try_clone().map_err(failed)?)
        .stderr(into)
        .spawn()
        .map_err(failed)?;
    let (tell, told) = channel();
    std::thread::spawn(move || {
        let mut words = Vec::new();
        let _ = said.read_to_end(&mut words);
        tell.send(words)
    });
    let words = told.recv_timeout(ANSWER);
    if words.is_err() {
        let _ = child.kill();
    }
    let ended = child.wait().map_err(failed)?;
    let words = words.map_err(|_| {
        let line = argv.join(" ");
        format!("`{line}` gave no answer within {} s", ANSWER.as_secs())
    })?;
    let words = String::from_utf8_lossy(&words);
    Ok((ended.success(), clip(words.trim(), WORDS).to_owned()))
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
    fn a_version_is_found_among_other_words() {
        assert_eq!(version("codex-cli 0.180.0"), Some([0, 180, 0]));
        assert_eq!(version("v2.1.90-beta.3 (Some Agent)"), Some([2, 1, 90]));
        assert_eq!(version("error: 12 problems"), None);
    }
}
