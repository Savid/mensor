//! Shell integration: for bash and zsh, startup files that load the user's own and then mark the prompt and each
//! command with the semantic-prompt sequences (OSC 133) and report the working directory (OSC 7). The marks tell the
//! harness exactly when a command started and ended, and its exit status.

use std::path::{Path, PathBuf};

/// The shells the harness integrates with.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Shell {
    /// GNU bash.
    Bash,
    /// The Z shell.
    Zsh,
}

/// One mark the program sent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Mark {
    /// The prompt begins (`133;A`).
    PromptStart,
    /// The prompt ends and input begins (`133;B`).
    PromptEnd,
    /// The command line was accepted and runs (`133;C`).
    CommandStart,
    /// The command ended with this status, when given (`133;D;N`).
    CommandEnd(Option<i32>),
    /// The working directory (`7;file://host/path`).
    Cwd(String),
    /// The window title (`0;…` or `2;…`).
    Title(String),
}

/// The mark an OSC payload carries, if it is one the harness reads.
pub fn mark(osc: &str) -> Option<Mark> {
    let (code, rest) = osc.split_once(';').unwrap_or((osc, ""));
    match code {
        "133" => {
            let mut parts = rest.split(';');
            match parts.next()? {
                "A" => Some(Mark::PromptStart),
                "B" => Some(Mark::PromptEnd),
                "C" => Some(Mark::CommandStart),
                "D" => Some(Mark::CommandEnd(parts.next().and_then(|s| s.parse().ok()))),
                _ => None,
            }
        }
        "7" => {
            let after = rest.strip_prefix("file://")?;
            let path = &after[after.find('/')?..];
            Some(Mark::Cwd(percent_decoded(path)))
        }
        "0" | "2" => Some(Mark::Title(rest.to_owned())),
        _ => None,
    }
}

/// `%XX` escapes decoded; anything else as it is.
fn percent_decoded(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while let Some(&b) = bytes.get(i) {
        let hex = s
            .get(i + 1..i + 3)
            .and_then(|h| u8::from_str_radix(h, 16).ok());
        if let (b'%', Some(byte)) = (b, hex) {
            out.push(byte);
            i += 3;
        } else {
            out.push(b);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// How to start an integrated shell: which it is, its arguments, and what to add to its environment.
#[derive(Debug, PartialEq, Eq)]
pub struct Integrated {
    /// Which shell it is.
    pub shell: Shell,
    /// The command line that starts it integrated.
    pub argv: Vec<String>,
    /// The variables to add to its environment.
    pub env: Vec<(&'static str, String)>,
}

/// The shell `argv` starts and the arguments that integrate it, or `None` when it is no interactive bash or zsh, or
/// its arguments choose their own startup files or a script.
pub fn integrate(argv: &[String], dir: &Path) -> Option<Integrated> {
    let (program, rest) = argv.split_first()?;
    let name = Path::new(program).file_name()?.to_str()?;
    let shell = match name {
        "bash" => Shell::Bash,
        "zsh" => Shell::Zsh,
        _ => return None,
    };
    let own = |a: &String| {
        matches!(
            a.as_str(),
            "--rcfile" | "--init-file" | "--norc" | "--no-rcs" | "-f" | "-c" | "-s"
        ) || !a.starts_with('-')
    };
    if rest.iter().any(own) {
        return None;
    }
    match shell {
        Shell::Bash => {
            let rc = dir.join("bashrc").to_string_lossy().into_owned();
            let mut argv = vec![program.clone(), "--rcfile".to_owned(), rc];
            argv.extend(rest.iter().cloned());
            Some(Integrated {
                shell,
                argv,
                env: Vec::new(),
            })
        }
        Shell::Zsh => {
            let zdot = dir.join("zsh").to_string_lossy().into_owned();
            Some(Integrated {
                shell,
                argv: argv.to_vec(),
                env: vec![("ZDOTDIR", zdot)],
            })
        }
    }
}

const BASHRC: &str = r#"# tty-harness: the user's own startup file, then the semantic-prompt marks (OSC 133) and the working directory (OSC 7).
if [ "${TTY_HARNESS_CLEAN:-}" = 1 ]; then
    PS1='$ '
    unset PS0 PROMPT_COMMAND
elif [ -f "$HOME/.bashrc" ]; then
    . "$HOME/.bashrc"
fi
__tty_harness_mark() { local s=$?; printf '\033]133;D;%s\007\033]7;file://%s%s\007' "$s" "${HOSTNAME:-}" "$PWD"; return $s; }
PROMPT_COMMAND="__tty_harness_mark${PROMPT_COMMAND:+; $PROMPT_COMMAND}"
PS1="\[\033]133;A\007\]${PS1}\[\033]133;B\007\]"
PS0="\033]133;C\007${PS0:-}"
"#;

const ZSHRC: &str = r#"# tty-harness: the user's own startup file, then the semantic-prompt marks (OSC 133) and the working directory (OSC 7).
__tty_harness_zdotdir="$ZDOTDIR"
if [[ ${TTY_HARNESS_CLEAN:-} == 1 ]]; then
    PS1='$ '
elif [[ -f "$HOME/.zshrc" ]]; then
    ZDOTDIR="$HOME"; source "$HOME/.zshrc"; ZDOTDIR="$__tty_harness_zdotdir"
fi
__tty_harness_precmd() { local s=$?; print -n "\e]133;D;${s}\a\e]7;file://${HOST}${PWD}\a"; }
__tty_harness_preexec() { print -n "\e]133;C\a"; }
typeset -ga precmd_functions preexec_functions
precmd_functions=(__tty_harness_precmd ${precmd_functions:#__tty_harness_precmd})
preexec_functions+=(__tty_harness_preexec)
PS1=$'%{\e]133;A\a%}'"${PS1}"$'%{\e]133;B\a%}'
"#;

/// Writes the startup files into the session directory `dir`; returns where they are.
pub fn write_files(dir: &Path) -> Result<PathBuf, String> {
    let zdot = dir.join("zsh");
    std::fs::create_dir_all(&zdot).map_err(|e| format!("cannot make {}: {e}", zdot.display()))?;
    for (path, text) in [(dir.join("bashrc"), BASHRC), (zdot.join(".zshrc"), ZSHRC)] {
        std::fs::write(&path, text).map_err(|e| format!("cannot write {}: {e}", path.display()))?;
    }
    Ok(dir.to_path_buf())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn marks_are_read_from_oscs() {
        assert_eq!(mark("133;A"), Some(Mark::PromptStart));
        assert_eq!(mark("133;D;127"), Some(Mark::CommandEnd(Some(127))));
        assert_eq!(mark("133;D"), Some(Mark::CommandEnd(None)));
        assert_eq!(
            mark("7;file://host/tmp/a%20b"),
            Some(Mark::Cwd("/tmp/a b".to_owned()))
        );
        assert_eq!(mark("7;file:///srv"), Some(Mark::Cwd("/srv".to_owned())));
        assert_eq!(mark("2;vim"), Some(Mark::Title("vim".to_owned())));
        assert_eq!(mark("52;c;aGk="), None);
        assert_eq!(mark("133;Z"), None);
    }

    #[test]
    fn only_interactive_shells_that_keep_their_startup_files_are_integrated() {
        let dir = Path::new("/s");
        let v = |a: &[&str]| -> Vec<String> { a.iter().map(|s| (*s).to_owned()).collect() };
        assert_eq!(
            integrate(&v(&["/bin/bash", "--noprofile"]), dir),
            Some(Integrated {
                shell: Shell::Bash,
                argv: v(&["/bin/bash", "--rcfile", "/s/bashrc", "--noprofile"]),
                env: vec![],
            })
        );
        assert_eq!(
            integrate(&v(&["zsh"]), dir),
            Some(Integrated {
                shell: Shell::Zsh,
                argv: v(&["zsh"]),
                env: vec![("ZDOTDIR", "/s/zsh".to_owned())],
            })
        );
        assert!(integrate(&v(&["bash", "--norc"]), dir).is_none());
        assert!(integrate(&v(&["bash", "-c", "ls"]), dir).is_none());
        assert!(integrate(&v(&["bash", "script.sh"]), dir).is_none());
        assert!(integrate(&v(&["python3"]), dir).is_none());
    }
}
