//! Shell integration: a startup file that has Python's REPL mark its prompt, and, for bash and zsh, startup files that
//! optionally load the user's own and then mark the prompt and each command with the semantic-prompt sequences (OSC 133)
//! and report the working directory (OSC 7). The marks tell the harness exactly when a command started and ended, and its
//! exit status.

use std::path::Path;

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
    /// The prompt of the shell with this pid begins, and the command before it ended with this status (`133;A;PID;N`). A
    /// shell started from this one may inherit its prompt, marks included.
    PromptStart(u32, Option<i32>),
    /// That prompt ends and input begins (`133;B;PID`).
    PromptEnd(u32),
    /// The command line was accepted and runs (`133;C`), or, with a number (`133;C;N`), this is how many have by a
    /// prompt.
    CommandStart(Option<u64>),
    /// The command ended (`133;D`).
    CommandEnd,
    /// The working directory (`7;file://host/path`).
    Cwd(String),
    /// The window title (`0;…` or `2;…`).
    Title(String),
}

/// The mark an OSC payload carries, if it is one the harness reads. A prompt's or a command's ends in `key`: other
/// programs write such marks too, as a shell started from this one or on another machine does.
pub fn mark(osc: &str, key: &str) -> Option<Mark> {
    let (code, rest) = osc.split_once(';').unwrap_or((osc, ""));
    match code {
        "133" => {
            let mut parts = rest.strip_suffix(key)?.split(';');
            match parts.next()? {
                "A" => Some(Mark::PromptStart(
                    parts.next()?.parse().ok()?,
                    parts.next()?.parse().ok(),
                )),
                "B" => Some(Mark::PromptEnd(parts.next()?.parse().ok()?)),
                "C" => Some(Mark::CommandStart(
                    parts.next().and_then(|n| n.parse().ok()),
                )),
                "D" => Some(Mark::CommandEnd),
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
pub fn integrate(argv: &[String], dir: &Path, clean: bool) -> Option<Integrated> {
    let (program, rest) = argv.split_first()?;
    let name = Path::new(program).file_name()?.to_str()?;
    let shell = match name {
        "bash" => Shell::Bash,
        "zsh" => Shell::Zsh,
        _ => return None,
    };
    // Login bash skips --rcfile even with --noprofile. Only accept flags
    // known to keep the clean integration active, including in combinations.
    if clean
        && rest
            .iter()
            .any(|arg| arg != "-i" && !(shell == Shell::Bash && arg == "--noprofile"))
    {
        return None;
    }
    // Startup files of its own, a command, a script, or standard input. bash reads no --rcfile as a login shell or in
    // posix mode.
    let mut given = rest.iter();
    while let Some(arg) = given.next() {
        let flags = arg.strip_prefix(['-', '+'])?;
        let own = match (flags.strip_prefix('-'), shell) {
            (Some(long), _) => {
                matches!(long, "rcfile" | "init-file" | "norc" | "no-rcs")
                    || shell == Shell::Bash && matches!(long, "login" | "posix")
            }
            (None, Shell::Bash) => flags.contains(['c', 's', 'l']),
            (None, Shell::Zsh) => flags.contains(['c', 's', 'f']),
        };
        if own {
            return None;
        }
        // An option's name is an argument of its own.
        if !flags.starts_with('-') && flags.ends_with(['o', 'O']) {
            given.next();
        }
    }
    match shell {
        Shell::Bash => {
            let rc = dir.join("bashrc").to_string_lossy().into_owned();
            let mut argv = vec![program.clone(), "--rcfile".to_owned(), rc];
            if clean {
                argv.extend(["--noprofile".to_owned(), "-i".to_owned()]);
            } else {
                argv.extend(rest.iter().cloned());
            }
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
                argv: if clean {
                    vec![
                        program.clone(),
                        "--no-globalrcs".to_owned(),
                        "-i".to_owned(),
                    ]
                } else {
                    argv.to_vec()
                },
                env: vec![("ZDOTDIR", zdot)],
            })
        }
    }
}

const BASH_USER: &str = r#"if [ -f "$HOME/.bashrc" ]; then . "$HOME/.bashrc"; fi
"#;
const BASH_CLEAN: &str = "unset HISTFILE PS0 PROMPT_COMMAND\nPS1='$ '\n";
/// The prompt is marked again before each is shown, as the user's own hook may write it anew every time. bash gives it the
/// command's status whatever the hooks did, and only at its start, before a command in the prompt changes it. From bash 5.1
/// on, startup files that are read again set the first hook of the array only: so this one goes last. A shell started from
/// an older one, which has none of the functions, does not inherit the hooks. Before bash 4.4 there is no `PS0` to mark a
/// command's start, so each prompt says how many the shell has counted (`\#`).
const BASH_MARKS: &str = r#"__tty_harness_prompt() {
  printf '\033]133;D;KEY\007\033]7;file://%s%s\007' "${HOSTNAME:-}" "${PWD//%/%25}"
  [[ $PS0 == *KEY* ]] || PS0='\033]133;C;KEY\007'"$PS0"
  [[ $PS1 == *KEY* ]] || PS1=$__tty_harness_count'\[\033]133;A;$$;$?;KEY\007\]'"$PS1"'\[\033]133;B;$$;KEY\007\]'
}
__tty_harness_count=
if ((BASH_VERSINFO[0] * 100 + BASH_VERSINFO[1] < 404)); then __tty_harness_count='\[\033]133;C;\#;KEY\007\]'; fi
if ((BASH_VERSINFO[0] * 100 + BASH_VERSINFO[1] >= 501)); then
  PROMPT_COMMAND=("${PROMPT_COMMAND[@]:-}" __tty_harness_prompt)
else
  PROMPT_COMMAND="${PROMPT_COMMAND:-}"$'\n'__tty_harness_prompt
  export -n PROMPT_COMMAND
fi
"#;

/// The variable that hands the shell the `ZDOTDIR` the session's takes the place of.
pub const USER_ZDOTDIR: &str = "TTY_HARNESS_ZDOTDIR";
/// zsh reads its startup files from the session's folder, so each reads the user's, from where the user keeps them.
const ZSH_ENV: &str = r#"__tty_harness_zdotdir="$ZDOTDIR"
if [[ -n "$TTY_HARNESS_ZDOTDIR" ]]; then ZDOTDIR="$TTY_HARNESS_ZDOTDIR"; else unset ZDOTDIR; fi
unset TTY_HARNESS_ZDOTDIR
if [[ -f "${ZDOTDIR:-$HOME}/.zshenv" ]]; then source "${ZDOTDIR:-$HOME}/.zshenv"; fi
__tty_harness_user="${ZDOTDIR:-}"; export ZDOTDIR="$__tty_harness_zdotdir"
"#;
const ZSH_PROFILE: &str = r#"if [[ -f "${__tty_harness_user:-$HOME}/.zprofile" ]]; then source "${__tty_harness_user:-$HOME}/.zprofile"; fi
"#;
/// From here on the shell, and any it starts, has the user's folder and not the session's. macOS's own startup file has put
/// the history in the session's by now.
const ZSH_USER: &str = r#"if [[ -n "$__tty_harness_user" ]]; then ZDOTDIR="$__tty_harness_user"; else unset ZDOTDIR; fi
if [[ "$HISTFILE" == "$__tty_harness_zdotdir"/* ]]; then HISTFILE="${ZDOTDIR:-$HOME}/${HISTFILE:t}"; fi
if [[ -f "${ZDOTDIR:-$HOME}/.zshrc" ]]; then source "${ZDOTDIR:-$HOME}/.zshrc"; fi
"#;
const ZSH_CLEAN: &str = "unset HISTFILE ZDOTDIR\nPS1='$ '\n";
/// The prompt's end is marked as the line editor starts, once every hook has written the prompt it wants. It starts for
/// the rest of an unfinished command too, which is not marked. Startup files that are read again may take the line
/// editor's hook away, so each prompt sets it.
const ZSH_MARKS: &str = r#"__tty_harness_precmd() { print -n "\e]133;D;KEY\a\e]133;A;$$;$?;KEY\a\e]7;file://${HOST}${PWD//\%/%25}\a"; preexec_functions=(${preexec_functions:#__tty_harness_preexec} __tty_harness_preexec); add-zle-hook-widget line-init __tty_harness_line; }
__tty_harness_preexec() { print -n "\e]133;C;KEY\a"; }
__tty_harness_line() { if [[ $CONTEXT == start ]]; then print -n "\e]133;B;$$;KEY\a"; fi; }
typeset -ga precmd_functions preexec_functions
precmd_functions=(__tty_harness_precmd ${precmd_functions:#__tty_harness_precmd})
zmodload zsh/zle && autoload -Uz add-zle-hook-widget
"#;

/// The variable that has Python read a file as it starts a REPL.
pub const PYTHON_STARTUP: &str = "PYTHONSTARTUP";
/// The variable that hands that file the user's own.
pub const USER_PYTHON_STARTUP: &str = "TTY_HARNESS_PYTHONSTARTUP";
/// Python's REPL marks no prompt, so its first is given a mark, after the user's own startup file. The mark goes before
/// the prompt and says what that shows, without its colours: macOS's line editor, libedit, writes one at the end there
/// too. What Python starts has the user's variable again.
const PYTHON: &str = r#"def _tty_harness():
    import os, re, sys
    user = os.environ.pop("TTY_HARNESS_PYTHONSTARTUP", "")
    os.environ.pop("PYTHONSTARTUP", None)
    if user:
        os.environ["PYTHONSTARTUP"] = user
        with open(user, "rb") as file:
            code = compile(file.read(), user, "exec")
        exec(code, globals())
    prompt = getattr(sys, "ps1", ">>> ")
    if isinstance(prompt, str):
        hidden = r"\x01[^\x02]*\x02|\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)|\x1b\[[0-?]*[ -/]*[@-~]|[\x00-\x1f]"
        shown = re.sub(hidden, "", prompt.rpartition("\n")[2])
        sys.ps1 = "\1\33]133;B;next=" + shown + "\7\2" + prompt
try:
    _tty_harness()
finally:
    del _tty_harness
"#;

/// Writes the file that has Python mark its prompt: its path.
pub fn write_python(dir: &Path) -> Result<String, String> {
    let path = dir.join("python.py");
    std::fs::write(&path, PYTHON).map_err(|e| format!("cannot write {}: {e}", path.display()))?;
    Ok(path.to_string_lossy().into_owned())
}

/// Write the session's startup files, whose marks end in `key`. No clean-mode switch is passed to descendants.
pub fn write_file(dir: &Path, shell: Shell, clean: bool, key: &str) -> Result<(), String> {
    let (path, init, marks) = match shell {
        Shell::Bash => (
            dir.join("bashrc"),
            if clean { BASH_CLEAN } else { BASH_USER },
            BASH_MARKS,
        ),
        Shell::Zsh => {
            let zdot = dir.join("zsh");
            std::fs::create_dir_all(&zdot)
                .map_err(|e| format!("cannot make {}: {e}", zdot.display()))?;
            for (name, text) in [(".zshenv", ZSH_ENV), (".zprofile", ZSH_PROFILE)] {
                let path = zdot.join(name);
                std::fs::write(&path, if clean { "" } else { text })
                    .map_err(|e| format!("cannot write {}: {e}", path.display()))?;
            }
            (
                zdot.join(".zshrc"),
                if clean { ZSH_CLEAN } else { ZSH_USER },
                ZSH_MARKS,
            )
        }
    };
    std::fs::write(&path, [init, &marks.replace("KEY", key)].concat())
        .map_err(|e| format!("cannot write {}: {e}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn marks_are_read_from_oscs() {
        let mark = |osc| mark(osc, "k1");
        let start = |status| Some(Mark::PromptStart(42, status));
        assert_eq!(mark("133;A;42;127;k1"), start(Some(127)));
        assert_eq!(mark("133;A;42;;k1"), start(None));
        assert_eq!(mark("133;B;42;k1"), Some(Mark::PromptEnd(42)));
        assert_eq!(mark("133;C;k1"), Some(Mark::CommandStart(None)));
        assert_eq!(mark("133;C;7;k1"), Some(Mark::CommandStart(Some(7))));
        // Another program's.
        assert_eq!(mark("133;D;0"), None);
        assert_eq!(mark("133;B;42;k2"), None);
        assert_eq!(
            mark("7;file://host/tmp/a%20b"),
            Some(Mark::Cwd("/tmp/a b".to_owned()))
        );
        assert_eq!(mark("7;file:///srv"), Some(Mark::Cwd("/srv".to_owned())));
        assert_eq!(mark("2;vim"), Some(Mark::Title("vim".to_owned())));
        assert_eq!(mark("52;c;aGk="), None);
    }

    #[test]
    fn only_interactive_shells_that_keep_their_startup_files_are_integrated() {
        let dir = Path::new("/s");
        let v = |a: &[&str]| -> Vec<String> { a.iter().map(|s| (*s).to_owned()).collect() };
        assert_eq!(
            integrate(&v(&["/bin/bash", "--noprofile"]), dir, false),
            Some(Integrated {
                shell: Shell::Bash,
                argv: v(&["/bin/bash", "--rcfile", "/s/bashrc", "--noprofile"]),
                env: vec![],
            })
        );
        assert_eq!(
            integrate(&v(&["zsh"]), dir, false),
            Some(Integrated {
                shell: Shell::Zsh,
                argv: v(&["zsh"]),
                env: vec![("ZDOTDIR", "/s/zsh".to_owned())],
            })
        );
        for args in [["bash", "--norc"], ["bash", "--login"], ["bash", "-il"]] {
            assert!(integrate(&v(&args), dir, false).is_none(), "{args:?}");
        }
        assert!(integrate(&v(&["bash", "-c", "ls"]), dir, false).is_none());
        assert!(integrate(&v(&["bash", "script.sh"]), dir, false).is_none());
        assert!(integrate(&v(&["zsh", "-fi"]), dir, false).is_none());
        assert!(integrate(&v(&["python3"]), dir, false).is_none());
        for args in [
            ["bash", "-o", "vi"],
            ["bash", "-O", "extglob"],
            ["zsh", "-o", "vi"],
        ] {
            assert!(integrate(&v(&args), dir, false).is_some(), "{args:?}");
        }
    }
}
