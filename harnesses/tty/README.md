# tty-harness

Any program in a pseudo-terminal, behind the [harness contract](../kit/HARNESS.md):
a shell, a REPL, an installer, a full-screen program. The harness is the mechanism: it starts the program, types,
watches the screen and stops when something a caller would decide on might have changed. It never answers a prompt.

```sh
tty-harness start bash                       # a bash at its prompt, integrated
tty-harness run 'make test'                  # [done: exit 0] or [done: exit 2]
tty-harness run 'npm init'                   # [changed: the program waits for keys]
tty-harness run --timeout_ms 5000 'make all' # [bound: the command still runs after 5000 ms]
tty-harness wait --ready --timeout_ms 600000 # until it ends, [done: exit 0], or asks for something
tty-harness run --guard 'descend into' 'rm -ri build'   # [guard: …] at that prompt; it is left open
tty-harness send 'y\r'                       # the caller answers
tty-harness send --paste "$(cat f.py)" '\r'  # text of several lines, as one paste
tty-harness wait --text READY                # until the program writes READY, from the last reply on
tty-harness look                             # the screen and facts, without waiting
tty-harness stop                             # ends the program's session, and this one
tty-harness schema                           # every command and its bounded input, as JSON Schema
```

Options go before the operand: all that follows it is typed.

A reply shows what the program wrote that no reply showed before: the rows that scrolled off, the newest 16 KiB of them,
then those on the screen that say something new, with a note where rows between them are left out. What a program erased
or drew over before a reply could show it is in none. A full-screen program's screen is shown whole, as `look` shows
any.

With `--json` every reply is the contract's envelope: `view` is that text; `facts` holds `running`, `cursor`, `shell`,
`at_prompt`, `waiting`, the `Known` values `last_exit`, `cwd` and `title`, and, once the program has ended, its
`exit_status`; `trace` holds what `send` typed, each command's start and exit, the prompt a guard stopped at, a new
window title, and the program's end.

| Command | Input | Stops with |
|---|---|---|
| `start` | `argv` (operand), `rows` 2–200, `cols` 10–500, `cwd`, `plain`, `clean`, `timeout_ms` | done at the prompt (integrated shells) or once output is quiet; ended; bound |
| `look` | | done, with the whole screen |
| `send` | `paste`, `keys` (operand, escapes `\e \r \n \t \\ \xHH`), `guard`, `quiet_ms`, `timeout_ms` | done once output is quiet, which is not to say the program is; guard (keys after the prompt are not sent); ended; bound, saying how much went |
| `run` | `line` (operand), `guard`, `timeout_ms` | done with `exit N`, or, in a REPL, once it waits for more; changed when the command waits for input, or the shell ran nothing; guard; bound (still running); ended |
| `wait` | `ready`, `text`, `gone`, `quiet_ms`, `guard`, `timeout_ms` | done, saying which; changed when the command ends or waits for input before the text comes; guard; ended; bound. With no target: changed once the screen is not the one last shown, at once if it is not already; done at once when an integrated shell is at its prompt with nothing new |
| `stop` | | done |

A `run` line, the keys and a paste are each at most 32,768 characters, and a request 64 KiB. The terminal has a limit of
its own: a program that reads whole lines, as `cat` does, gets at most 4,095 bytes of each.

Exit codes: 0 done, 2 changed, guard or bound, 3 ended, 64 refused, 1 error.

## Working, done, or waiting

`facts.at_prompt` is true when a shell or REPL has run what `run` gave it. Otherwise `facts.waiting` says what the
program in the foreground is seen to wait for: a `line`, a `hidden` line, as a password is, or `keys`, which an editor,
a pager, a menu or a REPL takes as they are typed. With `null` it is working, and `unknown` says that the system does
not show which.

On Linux this comes from the kernel, not from the screen: the terminal's modes, and whether a process in its foreground
sleeps in a read of the terminal, or, when it takes keys, in a `poll` (`/proc/PID/task/*/syscall`). What it cannot tell:

- Another user's program, such as one under `sudo`, cannot be looked at, nor can any where the kernel forbids it. It is
  `unknown`, but for a password prompt.
- A program may take keys, or read lines, while it works: `ssh`, `docker -it`, `script`, tmux and, for root, `sudo` pass
  keys on, and Node's REPL takes them during an `await`. `run` and `wait --ready` stop there; `wait` for a text or for
  quiet does not.
- One that polls before it reads a line, as `read -t` and Node's `process.stdin` do, is not seen to wait.

macOS shows nobody but root what a process waits for, so there every program is `unknown`, but for one that reads a
hidden line and one at a prompt it marks. `run` in bash, zsh and Python works all the same. A `run` whose command asks
for something, or a `wait --ready` for a program that marks no prompt, goes on until its time is up: name the question
with `--guard` or `--text`, or look. With a `--guard`, only the first line of keys goes to such a program. macOS's own
bash (3.2) takes no paste, so there `run` refuses several lines, or a tab: use zsh.

`run` gives a line only to a prompt: an integrated shell's, or one whose end the program marks, as OSC 133;B does.
`facts.at_prompt` is true at either. Python's REPL marks its own, as `start` hands it a startup file that sees to it,
after the user's (`PYTHONSTARTUP`), whether Python is the program or a shell in it starts it, unless that shell sets the
variable itself. A Python built with libedit, as uv's before 3.13 are, shows no mark. psql, gdb and Node mark none: use
`send` and `wait --ready` there, or give their prompt the mark. A question is not a prompt, so `run` leaves it alone. An
exit status is only an integrated shell's to give. A block in Python ends with an empty line, as when it is typed.

A program runs on between requests: a thread reads what it writes, and answers what it asks its terminal.

## Sessions

`schema` reports `"sessions": "independent"`: each daemon starts its own shell on its own pseudo-terminal, so
two sessions never touch each other.

## Shell integration

`start bash` and `start zsh` load the user's own startup files and then add the semantic-prompt marks (OSC 133: prompt
end, command start, command end with its status) and the working directory (OSC 7). Each mark ends in a value made for
this start, so another shell's marks, or a file that holds some, are not taken for this one's. bash gets `--rcfile
<session>/bashrc`; zsh gets `ZDOTDIR=<session>/zsh`. `run` gets the exit status from them: it waits for the command's
end mark, not for a guess at quiet. The line, or several, goes to the shell as one paste, so the user's key bindings do
not rewrite it, though zsh's `bracketed-paste-magic` may still quote a URL. A prompt the user's own hook writes anew
each time, as starship's and powerlevel10k's do, is marked each time. Startup files that are read again and set all of
bash's `PROMPT_COMMAND`, as `PROMPT_COMMAND=(a b)` does, take the marks away, and `run` is refused from then on.
`--plain`, or arguments that choose other startup files (`--norc`, `--rcfile`, zsh's `-f`, bash's `-l` and `--posix`) or
a script, leave the shell as it is; `send` and `wait` still work.

Use `start --clean bash` or `start --clean zsh` (JSON `"clean": true`) to keep command
tracking while skipping the user's startup files and persistent shell history. The
shell retains `HOME`. This setting applies only to that start. Nested shells select
their own startup files. Clean zsh disables global startup files after the mandatory
system `zshenv`. System Bash configuration may still run. Commands and their output
can still appear in replies.

Clean mode accepts `-i` and, for Bash, `--noprofile`. The harness refuses login shells,
other arguments, other programs and `--plain` with `--clean` before starting anything.
Login Bash would bypass the startup file that installs command tracking.

## The pseudo-terminal

The terminal comes from `rustix` (`grantpt`, `unlockpt`, `ptsname`). The crate's one `unsafe` is what the program does
between fork and exec, which safe Rust cannot: `setsid()` and `TIOCSCTTY`, so that it leads a session whose controlling
terminal this is, and, through `libc`, SIGHUP, SIGINT, SIGQUIT, SIGTSTP, SIGTTIN, SIGTTOU and SIGPIPE set back to their
defaults: a signal ignored at exec stays ignored, so a harness started under `nohup` or as a script's background job
would otherwise give every program a Ctrl-C that does nothing.

The screen is kept as `xterm` keeps it, the `TERM` a program is given. Arrows, Home and End are sent as `\e[A` and so
on, and reach a program that asked for their application form in that form. `unicode-width` says how many columns a
character takes. A program on the alternate screen, as a full-screen one is, leaves the main screen as it was, and what
scrolls off its own is in no reply.

A `run` or `wait` ends within 2 s once its caller has gone, or for a `stop`. The command runs on, and the next reply
shows what it wrote.

The program's exit is waited for on a pidfd (Linux 5.3 and later, with a short bounded retry on older kernels) or a
kqueue (macOS). `stop` sends SIGHUP to the program's process group, then SIGKILL to what is left, so background jobs end
with it, and so does what has moved to a session of its own (`setsid`, a daemon).

## Building

From the repository's root:

```sh
cargo build --profile harness --locked -p tty-harness   # target/harness/tty-harness
make check-harnesses
```

`--release` is the workspace's release profile, built for size (opt-level `"s"`); a harness's binary is built with
`--profile harness` (opt-level 3), as `make build-harnesses` builds them all.

The tests drive real bash (and zsh when installed) through the built binary, check the contract with harness-kit's
conformance checker, and compare screens against `tests/goldens` (`GOLDENS_WRITE=1` rewrites them).
