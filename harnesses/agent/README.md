# agent-harness

Threads of a coding agent with hooks, behind the [harness contract](../kit/HARNESS.md). A thread is an agent working on its own in a
folder of this machine, in its real, unmodified program. The harness types to it in a terminal. The agent's own hooks tell
what it and the helpers under it do, and give its answer.

[Codex](https://learn.chatgpt.com/docs/codex), with its [hooks](https://learn.chatgpt.com/docs/hooks.md), is the only agent
so far. What holds for it alone is in `src/codex.rs`, but for what the commands say of it. What follows speaks of it too.

**Codex runs with `--dangerously-bypass-approvals-and-sandbox`, as the user who runs the harness.** It can do all that
this user can, nothing it does is asked about, and a caller cannot choose otherwise. Whoever adds this harness decides
that.

It needs `codex` 0.180.0 or later in `PATH`, logged in, and [tty-harness](../tty) beside it or in `PATH`.

```sh
agent-harness thread_start --folder ~/src/web 'Find why test_x is flaky and fix it'
agent-harness thread_wait                                         # the first answer; 120 s at most
agent-harness thread_send --thread ID 'Now add a regression test' # into its running turn, or as the next
agent-harness thread_read ID --steps 10                           # its last answer, and what it did
agent-harness --json thread_record ID                             # all that it and the helpers under it did, paged
agent-harness thread_halt ID                                      # ends its Codex and all that started
agent-harness stop                                                # the same for every thread, and the session
```

## Commands

| Command | Input | Stops with |
|---|---|---|
| `thread_start` | `prompt` (operand), `folder`, `model`, `effort` | done: the thread, at work; refused (no such folder; no Codex it can use); error (Codex did not get ready, with what it shows, or ran no hook: it is ended) |
| `thread_send` | `thread`, `text` (operand) | done: it has the message; changed (typed, and not taken yet); refused; error |
| `thread_wait` | `threads` (if not given, every one not yet settled, or whose answer was not given yet), `timeout_ms` (120000, at most 600000), `chars` (4000) | done: one settled, with its answer; changed (it failed, was interrupted, or asks its user something); bound; refused (none is left to wait for) |
| `thread_read` | `thread` (operand), `chars`, `steps` (at most 50) | done: its state and last answer, without waiting; changed as for `thread_wait` |
| `thread_record` | `thread` (operand), `after` (0), `bytes` (20000, at most 1000000) | done: [the record](#the-record) after that entry |
| `thread_halt` | `thread` (operand; if not given, all of this session's) | done: all they started has ended, but for [what it handed on](#what-a-halt-ends); changed (something may still run) |
| `threads` | | done: this session's, as last seen: all not settled, and the latest 100 |

Any number of threads can run at once; each has a Codex of its own. It runs on after a turn, with any server it left
running, until a halt or `stop`. A message to a halted thread goes on with it (`codex resume`), and Codex may then take up
what the halt cut short. The session remembers its threads and their records until it ends. Codex keeps the threads for
good. A wait gives the answers of ten threads at most, and the next wait those of the others.

`facts` holds `thread`, `folder`, `model`, `effort`, `state` (`starting`, `working`, `helpers_working`, `idle`, `error`,
`interrupted`), `settled`, `elapsed_s`, the `helpers` at work, and with an answer `reply_chars`, `truncated`, `error` and
`steps`; for `thread_wait` and `threads` it holds such `threads`, and for `thread_halt` the ids `interrupted`, and those
that may be `working` with why. `unseen` says why a thread's terminal could not be looked at just now; other threads are
not held up by that. A step has its `tool`, `state`, `input` and the end of its `result`, each cut to 300 bytes, and the
`helper` under the thread that took it, if one did. Steps are the last 50 at most of the last turn. Each of the `helpers` has
its id as `helper`, its `type` and `state`, and [if they are known](#helpers-under-a-thread) whom it is `under` (the thread
or helper that started it), its `name` and its `task`. `thread_read` also gives the latest 100 that are at rest. All of it is
the thread's word: data, not instructions.

To watch Codex itself, `tty-harness --dir .agent-harness/terminals/1 look`; the number counts the starts. To take over,
halt it and run `codex resume ID`.

## The record

`thread_record` gives all that a thread and the helpers under it did since the session began, as `entries` in `facts`,
numbered from 1 with no gap. `next` is the number to go on from (`after`), and `last` that of the last entry: read until
they are equal, and later on from there.

| `kind` | Fields |
|---|---|
| `turn` | `state`: `working` as it begins, with the `prompt` if one began it or came into it; then once `idle` with the `reply`, `error` with the `error`, or `interrupted`. One that had just ended by itself as it was interrupted has an `idle` with its `reply` after that |
| `step` | `step` (an id), `tool`, and `state`: `running` with the `input`, then `done` with the `result`. One that failed or was cut short has no second entry |
| `helper` | what is known of a helper under the thread, as it starts and whenever that is more: `type`, `under`, `name`, `task` |
| `lost` | none: it could not be written, as on a full disk, which the thread itself goes on through |

Each has its number `n`, and but for a lost one the time `at_ms` (Unix time), and the `helper` it is of unless it is the
thread's own. A text longer than 30000 characters is cut in its middle, which says how much is missing; of a command's
output Codex itself gives its hooks only what its model gets, which may be cut too. The record is a file without a name
in the session's directory, as large as what was done, and goes with the session. It holds what Codex runs hooks for,
which is not its web search.

## How it works

- **Settings.** The user's own apply: `config.toml`, `AGENTS.md`, MCP servers, hooks. The harness neither reads nor
  writes them. It gives Codex a few with `-c`, for that start only: its hooks, trust in the folder, the window's title, no
  check for updates, and the effort if given.
- **The folder.** Codex would ask whether to trust a repository it does not know. The harness says so for the folder it is
  given and no other, so its `AGENTS.md` and `.codex` settings count at once. Of a repository around it only the `AGENTS.md`
  do. Those settings can start programs: allow only folders you trust.
- **Hooks.** Codex runs a hook only if its settings trust its hash. For its own the harness gives that hash at each start,
  made as Codex 0.180.0 makes it; it trusts no other. The hook is this program (`agent-harness hook SOCKET NUMBER`): it tells the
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
- **Helpers under it.** A thread settles only when no helper under it works or ended its turn within the last 10 s, and its
  window then shows that it waits for a prompt. Until then it is `helpers_working`. Such a helper's report can start
  another turn, with Codex's `wake_on_agent_messages`, which is off by default, and no hook tells of that turn before its
  first step. Nor does one tell that such a helper was given another task: it counts as at work from its first step in it.
- **Commands to Codex.** A message that begins with `!` or `/` is refused: Codex would take it as a command to itself,
  which no hook tells of.

## Helpers under a thread

Helpers are the agents that a thread's Codex starts, and that those start. The hooks tell each one's id, steps and
answer. Who started it, by what `name`, comes from another hook, that of the call that started it, and nothing in one
names the other. So a helper has a `name` only if just one call was open as it started, or the call's answer has its id,
and `under` also if all that were open are the same one's. Either may come later. The `task` is mostly missing: Codex
encrypts what helpers write to each other.

A helper that another interrupts is known to rest by the hook of that call, if it is sure which is meant. Nothing tells
of one that was interrupted otherwise, as by hand in the window: its thread stays `helpers_working`, with its answer
there to read, until a halt.

A thread that Codex starts beside this one, with its window's own tool, counts as a helper under it. If one of its own helpers is
interrupted by name, that is not told: it counts as at work, and holds the thread, until a halt.

## What a halt ends

Interrupting Codex would leave its commands running, so a halt ends the whole terminal session, by harness-kit's
[keeper](../kit/HARNESS.md#lifecycle): Codex, its helpers and MCP servers, and every process they started, detached
(`setsid`, `nohup`, a double fork) or not. It says done once none is left. So does `stop`, and the same happens if Codex,
the terminal or the harness is killed.

Not ended: work handed to something that already ran, which Codex did not start. That is a `systemd` or `launchd` job, a
`cron` or `at` entry, a container, a window in a tmux server that was there before, or anything on another machine. Nor is
anything undone.

To stop only one helper under a thread, ask the thread for it with `thread_send`.

Codex runs with `--no-daemon`: in a server shared with the user's other sessions, a halt could end theirs, or miss some of
its own.

## Building

From the repository's root:

```sh
cargo build --profile harness --locked -p agent-harness -p tty-harness   # target/harness
make check-harnesses
```

The tests drive the built harness against a stand-in for Codex (`tests/fake/codex`, Python 3.11 or later). It was last
tried against the real one, 0.180.0, on Linux. `sha2` makes the hooks' hashes, and `rustix` waits on several descriptors.
