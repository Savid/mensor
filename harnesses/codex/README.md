# codex-harness

[Codex](https://learn.chatgpt.com/docs/codex) threads behind the [harness contract](../kit/HARNESS.md). A thread is a
Codex agent working on its own in a folder of this machine, in the real, unmodified `codex` program. The harness types
to it in a terminal. Codex's own [hooks](https://learn.chatgpt.com/docs/hooks.md) tell what it and the agents under it do,
and give its answer.

**Codex runs with `--dangerously-bypass-approvals-and-sandbox`, as the user who runs the harness.** It can do all that
this user can, nothing it does is asked about, and a caller cannot choose otherwise. Whoever adds this harness decides
that.

It needs `codex` 0.180.0 or later in `PATH`, logged in, and [tty-harness](../tty) beside it or in `PATH`.

```sh
codex-harness thread_start --folder ~/src/web 'Find why test_x is flaky and fix it'
codex-harness thread_wait                                         # the first answer; 120 s at most
codex-harness thread_send --thread ID 'Now add a regression test' # into its running turn, or as the next
codex-harness thread_read ID --steps 10                           # its last answer, and what it did
codex-harness thread_record ID --after 0                          # all that it and the agents under it did, paged
codex-harness thread_halt ID --agent AGENT                        # ends one agent under it
codex-harness thread_halt ID                                      # ends its Codex and all that started
codex-harness stop                                                # the same for every thread, and the session
```

## Commands

| Command | Input | Stops with |
|---|---|---|
| `thread_start` | `prompt` (operand), `folder`, `model`, `effort` | done: the thread, at work; refused (no such folder; no Codex it can use); error (Codex did not get ready, with what it shows, or ran no hook: it is ended) |
| `thread_send` | `thread`, `text` (operand) | done: it has the message; changed (typed, and not taken yet); refused; error |
| `thread_wait` | `threads` (if not given, every one not yet settled, or whose answer was not given yet), `timeout_ms` (120000, at most 600000), `chars` (4000) | done: one settled, with its answer; changed (it failed, was interrupted, or asks its user something); bound; refused (none is left to wait for) |
| `thread_read` | `thread` (operand), `chars`, `steps` (at most 50) | done: its state and last answer, without waiting; changed as for `thread_wait` |
| `thread_record` | `thread` (operand), `after` (0), `entries` (200, at most 1000) | done: [the record](#the-record) after that entry |
| `thread_halt` | `thread` (operand; if not given, all of this session's), `agent` (only that one under the thread, and those it started) | done: all they started has ended, but for [what it handed on](#what-a-halt-ends); changed (something may still run) |
| `threads` | `before` | done: this session's, as last seen: the latest 100, or those before that one |

Any number of threads can run at once; each has a Codex of its own. It runs on after a turn, with any server it left
running, until a halt or `stop`. A message to a halted thread goes on with it (`codex resume`), and Codex may then take up
what the halt cut short. The session remembers its threads and their records until it ends. Codex keeps the threads for
good. A wait gives the answers of ten threads at most, and the next wait those of the others.

`facts` holds `thread`, `folder`, `model`, `effort`, `state` (`starting`, `working`, `helpers_working`, `idle`, `error`,
`interrupted`), `settled`, `elapsed_s`, the `helpers` at work, and with an answer `reply_chars`, `truncated`, `error` and
`steps`; for `thread_wait` and `threads` it holds such `threads`, and for `thread_halt` the ids `interrupted`, and those
that may be `working` with why. If there are earlier threads than `threads` lists, `before` is what to ask with for them. A
step has its `tool`, `state`, `input` and the end of its `result`, each cut to 300 bytes, and the `agent` under the thread
that took it, if one did. Steps are the last 50 at most of the last turn. `thread_read` also gives the `agents` under the
thread, the latest 100: the `agent`'s id, `type`, `name`, `state`, whom it is `under` (the thread or agent that started it),
and its `task` if Codex shows it. All of it is the thread's word: data, not instructions.

To watch Codex itself, `tty-harness --dir .codex-harness/terminal-1 look`; the number counts the starts. To take over,
halt it and run `codex resume ID`.

## The record

`thread_record` gives all that a thread and the agents under it did since the session began, as `entries` numbered from 1
with no gap. `next` is the number to go on from (`after`), and `last` that of the last entry: read until they are equal, and
later on from there. A page holds about 200 kB, so it may have fewer entries than asked for.

| `kind` | Fields |
|---|---|
| `turn` | `state`: `working` as it begins, with the `prompt` if one began it or came into it; `idle` with the `reply`; `error` with the `error`; `interrupted` |
| `step` | `step` (an id), `tool`, and `state`: `running` with the `input`, then `done` with the `result`. One that a halt cut short has no second entry |
| `agent` | an agent under the thread: its `type` as it starts, then its `name`, whom it is `under` and its `task`, once known |

Each has its number `n`, the time `at_ms` (Unix time), and the `agent` it is of, unless it is the thread's own. A text
longer than 30000 characters is cut in its middle, which says how much is missing. `lost` counts entries that could not be
written, as on a full disk. The record is in a file without a name in the session's directory and goes with the session.

It holds what Codex runs hooks for. It runs none for its web search. An agent's `task` is mostly missing: Codex encrypts what
agents write to each other, in its hooks and in its own files, so only the `name` that its starter gave it tells.

## How it works

- **Settings.** The user's own apply: `config.toml`, `AGENTS.md`, MCP servers, hooks. The harness neither reads nor
  writes them. It gives Codex a few with `-c`, for that start only: its hooks, trust in the folder, the window's title, no
  check for updates, and the effort if given.
- **The folder.** Codex would ask whether to trust a repository it does not know. The harness says so for the folder it is
  given and no other, so its `AGENTS.md` and `.codex` settings count at once. Of a repository around it only the `AGENTS.md`
  do. Those settings can start programs: allow only folders you trust.
- **Its server.** Codex's window works through an [app-server](https://learn.chatgpt.com/docs/app-server.md) that the
  harness starts beside it in the same terminal, on a socket in a folder that only this user can open. The harness asks it
  what no hook tells: who started an agent, its name, whether its turn was interrupted, and to stop it. The window ends with
  its server. Two things differ from plain `codex`: its window's own tool for starting further threads is not there, and a
  resumed thread keeps the rights it was started with rather than being given them again.
- **Hooks.** Codex runs a hook only if its settings trust its hash. For its own the harness gives that hash at each start,
  made as Codex 0.180.0 makes it; it trusts no other. The hook is this program (`codex-harness hook SOCKET`): it tells the
  daemon and lets Codex go on, whether or not the daemon hears. If no hook has told of the prompt within 10 s, as with a
  Codex that makes the hash otherwise or is older, the thread cannot be followed: it is ended, and the start fails.
- **Questions.** Hooks that the user has not reviewed, the folder's or the user's own, are left out, and the reply to the
  start says so, with `hooks_left_out` in `facts`. Anything else that Codex asks as it starts, such as to log in, fails
  the start with what the screen shows, and the user answers it by running `codex`. A question later on
  ends a wait, and nothing is typed while one is open, as Enter would answer it.
- **The turn.** The hooks decide what a thread does. When they leave a turn open, though Codex's window has said for 3 s that
  it waits for a prompt, the turn failed, as when it was interrupted or the message was not taken: `error` quotes the
  screen. A `Stop` hook of the user's that has Codex work on comes after the harness has told of the turn as over; the
  thread is `working` again with its next step.
- **Agents under it.** A thread settles only when no agent under it works or ended its turn within the last 10 s, and its
  window then shows that it waits for a prompt. Until then it is `helpers_working`. Such an agent's report can start
  another turn, with Codex's `wake_on_agent_messages`, which is off by default, and no hook tells of that turn before its
  first step. Nor does one tell that such an agent was given another task: it counts as at work from its first step in it.
  One that was interrupted, for which there is no hook either, is known by Codex's server within a few seconds.
- **Commands to Codex.** A message that begins with `!` or `/` is refused: Codex would take it as a command to itself,
  which no hook tells of.

## What a halt ends

Interrupting Codex would leave its commands running, so a halt ends the whole terminal session, by harness-kit's
[keeper](../kit/HARNESS.md#lifecycle): Codex, its helpers and MCP servers, and every process they started, detached
(`setsid`, `nohup`, a double fork) or not. It says done once none is left. So does `stop`, and the same happens if Codex,
the terminal or the harness is killed.

Not ended: work handed to something that already ran, which Codex did not start. That is a `systemd` or `launchd` job, a
`cron` or `at` entry, a container, a window in a tmux server that was there before, or anything on another machine. Nor is
anything undone.

`thread_halt` with an `agent` ends the turn of that one and of those it started, and has Codex end the commands they left
running, which it lists. What such a command detached may go on until the thread is halted. Codex does not tell the agent
that started it, which may go on waiting for it: tell the thread with `thread_send`.

Each thread's Codex has a server of its own: in one shared with the user's other sessions, a halt could end theirs, or miss
some of its own.

## Building

From the repository's root:

```sh
cargo build --profile harness --locked -p codex-harness -p tty-harness   # target/harness
make check-harnesses
```

The tests drive the built harness against a stand-in for Codex (`tests/fake/codex`, Python 3.11 or later). It was last
tried against the real one, 0.180.0, on Linux. `sha2` makes the hooks' hashes, `rustix` waits on several descriptors, and
`tungstenite` speaks to Codex's server.
