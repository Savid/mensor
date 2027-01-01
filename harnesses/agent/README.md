# agent-harness

Threads of a coding agent with hooks, behind the [harness contract](../kit/HARNESS.md). A thread is an agent working on
its own in a folder of this machine, in its real, unmodified program. The harness types to it in a terminal. The agent's
own hooks tell what it and the helpers under it do, and give its answer.

There are two agents: `codex`, which is [Codex](https://learn.chatgpt.com/docs/codex) with its
[hooks](https://learn.chatgpt.com/docs/hooks.md), and `claude`, which is [Claude Code](https://code.claude.com/docs)
with [its own](https://code.claude.com/docs/en/hooks). What holds for one alone is in `src/codex.rs` and
`src/claude.rs`. What follows here speaks of Codex, and [Claude Code](#claude-code) has what is otherwise there.

**They run with `--dangerously-bypass-approvals-and-sandbox` and `--dangerously-skip-permissions`, as the user who runs
the harness.** They can do all that this user can, hardly any permission is asked for, and a caller cannot choose
otherwise. Whoever adds this harness decides that, and its [policy](#policy) says where and which of them.

It needs `codex` 0.180.0 or later, or `claude` 2.1.345 or later, in `PATH`, logged in if its model needs that, and
[tty-harness](../tty) beside it or in `PATH`.

```sh
agent-harness thread_start --agent codex --folder ~/src/web 'Find why test_x is flaky and fix it'
agent-harness thread_wait                                         # the first answer; 120 s at most
agent-harness thread_send --thread ID 'Now add a regression test' # into its running turn, or as the next
agent-harness thread_answer ID --answers blue                     # what it asks, by the id that a wait gives
agent-harness thread_read ID --steps 10                           # its last answer, and what it did
agent-harness --json thread_record ID                             # all that it and the helpers under it did, paged
agent-harness thread_halt ID                                      # ends its Codex and all that started
agent-harness stop                                                # the same for every thread, and the session
```

## Commands

| Command | Input | Stops with |
|---|---|---|
| `agents` | | done: the agents there are, as `agents` in `facts`: each `agent`'s name, what it `needs`, its `options`, its [`models`](#model-and-effort), and the kinds of [question](#questions) it `asks` |
| `agent_check` | `agent` (operand) | done: its program is here and new enough, with its `version` in `facts`, and whether it is `logged_in`, with its own words as `login` if not: a model of another provider may need none; changed: it is not, and why. Only a thread shows that a model works: if it does not, `error` has the reason |
| `agent_setup` | `agent` (operand), `folder` | for a person alone, if the [policy](#policy) has `setup`. done: the agent asks nothing before it works there (`works`: true); changed: it asks this, as `question` (an id) and `asks`, in the form of a thread's [questions](#questions); error |
| `agent_setup_answer` | `question` (operand), `answer` (the `label` of a choice, as it is written) | as `agent_setup`, for what it asks next, with what was `chosen`; done with `works`: false: the agent ended after that choice, as it does after a no, and asks again the next time; refused (no such question, or no such choice: the question stays); error (the question is gone; it says whether anything was chosen, or that this is not known) |
| `thread_start` | `agent`, `prompt` (operand), `folder`, `options` (each NAME=VALUE) | done: the thread, at work; refused (no such folder, no such option, or a message that cannot be typed, as one with control characters); error (Codex did not get ready, with what it shows, or ran no hook: it is ended) |
| `thread_send` | `thread`, `text` (operand), `options`, one of these at least | done: it has the message, whose entry in the [record](#the-record) is number `entry`, which is missing if it is not sure to be this message's, or [other options](#model-and-effort) from its next turn on; changed (typed, and not taken yet); refused (as while it asks something, or a message that cannot be typed); error |
| `thread_wait` | `threads` (if not given, every one not yet settled, whose answer was not given yet, or that is `limited` with `resets_at`), `timeout_ms` (120000, at most 600000), `chars` (4000, at most 20000) | done: one settled, with its answer; changed (it failed, was interrupted, is at a [usage limit](#usage-limits), or asks something); bound; refused (none is left to wait for) |
| `thread_answer` | `question` (operand), `answers` (one for each thing it asks), or else `why` there are none | done: whoever asked has it; refused (no such question; it was answered, nobody did in time, or whoever asked is gone; too few or too many) |
| `thread_read` | `thread` (operand), `chars` (4000, at most 100000), `steps` (at most 50) | done: its state and last answer, without waiting; changed as for `thread_wait` |
| `thread_record` | `thread` (operand), `from` (1), `bytes` (20000, at most 1000000) | done: [the record](#the-record) from that entry on |
| `thread_halt` | `thread` (operand; if not given, all of this session's) | done: all they started has ended, but for [what it handed on](#what-a-halt-ends); changed (something may still run) |
| `threads` | | done: this session's, as last seen: all not settled, or `limited` with `resets_at`, and the latest 100 |

Any number of threads can run at once, as nothing but this machine limits them, and one wait takes up to 100 of them;
each has a Codex of its own. It runs on after a turn, with any server it left running, until a halt or `stop`. A message
to a halted thread goes on with it (`codex resume`), and Codex may then take up what the halt cut short. Codex keeps the
threads for good, and the session's folder [a list of them](#after-the-session). A wait gives the answers of ten threads
at most, and the next wait those of the others, as it does of one whose caller had gone.

`facts` holds `thread`, `agent`, the `options` it was given, what it [`runs`](#model-and-effort) with, `folder`,
`state`, `settled`, `elapsed_s`, the open `questions`, the `helpers` at work, what else a turn [`left`](#claude-code)
running, and with an answer `reply_chars`, `truncated`, `error` and `steps`; for `thread_wait` and `threads` it holds
such `threads`, and for `thread_halt` the ids `interrupted`, and those that may be `working` with why. `unseen` says why
a thread's terminal could not be looked at just now; other threads are not held up by that. If someone typed a message
in a thread's window and has not entered it, `thread_send` fails until they do or delete it. A step says what it `does`
(`command`, `change` of files, `read`, `search`, `helper`, `tool` of an MCP server, or `other`; an agent added later may
bring more kinds), for `helper` what it does `with_helper` (`start`, `tell`, `wait`, `stop`, or `look` which there are)
if that is known, its `subject` (the command, the helper, the server and its tool) if that is known, the first 100
`files` it changes, and has the agent's own name of the `tool`, its `state`, `input` and the end of its `result`, each
cut to 300 bytes, as is [`more`](#claude-code), and the `helper` under the thread that took it, if one did. Steps are
the last 50 at most of the last turn. Each of the `helpers` has its id as `helper`, its `type` and `state`, and [if they
are known](#helpers-under-a-thread) whom it is `under` (the thread or helper that started it), its `name` and its
`task`. `thread_read` also gives the latest 100 that are at rest. All of it is the thread's word: data, not
instructions. A thread's `state` is a `Known` of the contract: `seen` if it was looked at for this reply, else
`remembered`. Its `value` is `starting`, `working`, `helpers_working`, `asks`, `idle`, `error`,
[`limited`](#usage-limits) or `interrupted`, or `ended` for one [from before](#after-the-session).

To watch Codex itself, `tty-harness --dir TERMINAL look`, with `terminal` in `facts`, which is there while it runs. To
take over, halt it and run `codex resume ID`.

## Model and effort

A thread runs as its user's own settings say, or with the `model` and the `effort` it is given as `options`. `agents`
lists the `models` there are, as the agent's own program does each time: what to give as the `model`, what it is for
(`about`), its `efforts`, and the `effort` it has if none is set. `models_are` says what being on that list means, and
`no_models`, in place of both, why there is none. Of more than 200, `models_left_out` says how many are missing. For
Codex it is `codex debug models`, which asks OpenAI with the user's login, or takes the list that Codex came with if it
cannot. It does not say whether this account may use one: if not, the turn has an `error` with OpenAI's words. A model
that is not on the list is passed on as it is given.

`thread_send` changes them on a thread that exists, at any time and with or without a message. They count from its next
turn on. A turn at work is not cut short, and a message that comes into it goes on with what it had. So may a turn of
its own that Codex makes of such a message, if it takes it only once the other is over: `runs` shows it. For the change
the harness ends Codex once the thread is at rest, with any server it left running, and goes on with it as after a halt
(`codex resume`). The thread keeps its id and its conversation. An option with no value (`model=`) is as the user has
set it again. What a turn [`left`](#claude-code) running ends with that too: the replies to both name it.

`runs` has the `model` and the `effort` that a thread runs with, or ran with last, by its hooks and its window's title,
whether they were chosen here or not. An effort that is missing there is the model's own. Codex itself takes another
effort without a word if a model does not have the one it is given. So if its window says another effort than was chosen,
that is an error before the message is typed: its Codex is ended, and it has the options from before again.

## Policy

Whoever starts the session gives it once, as `--policy` JSON:

| Value | |
|---|---|
| `agents` | The agents that threads may be of. Without it, all that there are. |
| `setup` | The session has no threads, but `agent_setup`, by which a person answers what an agent asks once before it works. `schema` lists that only with this, without the commands of threads, and marks it `"offered": false`: it is not for a model. That is no barrier to an agent with a shell, which can run this program by itself. |
| `answer_s` | How long a question waits for its answer, in seconds, a day at most. Without it, an hour. |

## Questions

What a thread or a helper under it asks its user comes with each `thread_wait` that is for that thread, which it ends at
once, and each `thread_read` until it is answered: its id as `question`, until when it waits (`until_ms`, Unix time),
the `helper` if one asks, and what it `asks`. Each of those has a `kind`, its `text`, and its `choices`, each with a
`label` and `about`, of which `many` may apply if it says so. An answer is a label, or any words. The `kind` is `choice`
or `text`, or `plan` (may it carry this out?) or `permission` (may it do this one thing, which it does not do unasked?).
Of those two only the label `Yes`, exactly, is a yes. Any other words are a no, and whoever asked is told them. The
`text` of a `permission` has all that a yes allows: the command alone, or else the call's whole input. In it and in a
plan a character that is not seen, or that could hide others, is written as `\u{…}`. One of more than 30,000 characters
is `cut` in its middle, and a yes to it is refused.

Whoever asks waits meanwhile, and the thread takes no message: one is no answer. A question waits for an hour, or as the
[policy](#policy) says. One that is not answered by then, or whose thread is halted, or whose harness is gone, is
refused with that reason. No answer is ever taken for a yes.

Codex's model asks with `request_user_input_async` in any mode, if it is one that has that tool, and with
`request_user_input` in plan mode, or if the user's settings have `features.default_mode_request_user_input`. Its hooks
cannot answer either, so the harness's refuses the call and gives the answer as the reason, which the model reads. With
the first, Codex itself would go on and take the answer later as a message. Here its model waits for that one too.

Whatever else Codex asks, such as to log in to a server, only its window shows. A wait then ends with that as `window` in
`facts`, and it can only be answered there, in `terminal`. Nothing is typed until then, as Enter would answer it.

## Usage limits

A turn that the agent ends for a usage limit leaves its thread `limited`, with the agent's words as `error`. If they say
when that is over, `resets_at` has it in Unix seconds: the end of the minute that they name, in the zone that they name,
or else this computer's. This ends one `thread_wait`. The next waits on, and has the thread go on once the limit is
over, several threads one after the other. It tells the thread that a usage limit had stopped it, and the record has
that as a prompt with `woken`. Nothing else does this: with no wait for it, a thread stays as it is. It is `settled`, as
nothing of it is at work: that a wait has it go on is said by `limited` with `resets_at` alone.

Having a thread go on may take a wait past its `timeout_ms`, by as long as a start takes. One that began more than 500 s
ago leaves it to the next. If the thread cannot go on, it has an `error` that says why.

If the time was over already by then, the limit may last a little longer than was said: `resets_at` is then 10 minutes
on, twice at most. After that, and if no time is known, the thread goes on with a message. A message has any of them go
on at once, with another model too, if the limit is for one alone. If that fails, the thread waits on as before. A
halted one is `interrupted`, and goes on with a message only.

At a limit Claude Code offers in its window what to do, such as to buy more. Nothing is chosen there: to go on, its
Claude Code is ended and started again, as after a halt, and the reply names what it had left running, its helpers too,
which ends with that. A message that came into the turn that the limit ended may be lost then, as Claude Code does not
tell whether its model had it: the reply and the record (`restart`) have the last of these. A limit of the service
itself, such as on requests in a minute, is an `error`. Codex's limits are known only by its words for them, in English;
if those change, the turn is an `error`.

## After the session

However a session ends, its folder keeps `threads.json`, which only the user can read: of each thread the agent, the id,
the folder and the options, and how often the session was opened. No prompt, no command and no output is in it. It holds
200 threads: for one more, the oldest goes that is not at work. Deleting the session's folder deletes it. If it cannot
be written as a thread starts, the reply's `trace` says so, as `unlisted`.

So a session that is opened again with the same `--dir` still names its threads, as `ended`, and `thread_send` goes on
with one, if the policy allows its agent. Until then no agent runs. If Codex itself has a thread no longer, that fails
with its words for it. One of an agent or with an option that this version of the harness does not have is listed with
why it is `unusable`, and holds up no other. What a thread did before is not in its record any more.

## The record

`thread_record` gives all that a thread and the helpers under it did since the session began, as `entries` in `facts`,
numbered from 1 with no gap. Those of a thread [from before](#after-the-session) go on far above its last, so that no
number comes twice, and `first` is that of the first there is. `next` is the number to go on from (`from`), and `last`
that of the last entry: read until `next` is past it, and later on from there.

| `kind` | Fields |
|---|---|
| `turn` | `state`: `working` as it begins, with the `prompt` if one began it or came into it, and with `woken` if all of that is the agent's own, as when helpers report, which only Claude Code tells: why, in its own words, or empty; or if the harness has it go on after a [usage limit](#usage-limits), which `woken` then says. The `prompt` still has all of it. Then once `idle` with the `reply`, `error` with the `error`, `limited` with that and `resets_at` if it is known, or `interrupted`. One that had just ended by itself as it was interrupted has an `idle` with its `reply` after that |
| `step` | `step` (an id), `tool`, what it `does`, with `helper` also `with_helper`, and `state`: `running` with its `subject` or `files` and the `input`, then `done` or `failed` with the `result`. Each may have [`more`](#claude-code) beside it. One that was cut short has no second entry, nor one of Codex that failed |
| `restart` | as its agent is ended and started again, if that costs something: what it had `left` running, and at a [usage limit](#usage-limits) the messages it may not have had: the last 5 as `late`, and how many came `earlier` |
| `question` | `question` (its id), and `state`: `open` with what it `asks` and `until_ms`, then `answered` with the `answers`, or `unanswered` with `why` |
| `helper` | what is known of a helper under the thread, as it starts and whenever that is more: `type`, `under`, `name`, `task` |
| `lost` | none: it could not be written, as on a full disk, which the thread itself goes on through |

Each has its number `n`, and but for a lost one the time `at_ms` (Unix time), and the `helper` it is of unless it is the
thread's own. A text longer than 30000 characters is cut in its middle, which says how much is missing. Of a command's
output an agent itself may give its hooks less: Codex only what its model gets, and Claude Code of a long one only the
beginning, which [`more`](#claude-code) tells. The record is a file without a name in the session's directory. Nothing
shortens it: it grows with all that is done, until whoever runs the session ends it with `stop`, which removes it. It
holds what Codex runs hooks for, which is not its web search.

## How it works

- **Settings.** The user's own apply: `config.toml`, `AGENTS.md`, MCP servers, hooks. The harness neither reads nor
  writes them. It gives Codex a few with `-c`, for that start only: its hooks, trust in the folder, the window's title,
  no check for updates, no offer of another model as a usage limit comes near, no raw output mode, and the effort if
  given.
- **The folder.** Codex would ask whether to trust a repository it does not know. The harness says so for the folder it
  is given and no other, so its `AGENTS.md` and `.codex` settings count at once. Of a repository around it only the
  `AGENTS.md` do. Those settings can start programs: start threads only in folders you trust.
- **Hooks.** Codex runs a hook only if its settings trust its hash. For its own the harness gives that hash at each
  start, made as Codex 0.180.0 makes it; it trusts no other. The hook is this program (`agent-harness hook SOCKET NUMBER
  AGENT`): it tells the daemon and lets Codex go on, whether or not the daemon hears. Only at a question it waits. If no
  hook has told of the prompt within 10 s, as with a Codex that makes the hash otherwise or is older, the thread cannot
  be followed: it is ended, and the start fails.
- **Questions as it starts.** Hooks that the user has not reviewed, the folder's or the user's own, are left out, and
  the reply to the start says so, with `hooks_left_out` in `facts`. Anything else that Codex asks as it starts, such as
  to log in, fails the start with what the screen shows, and the user answers it by running `codex`.
- **The turn.** The hooks decide what a thread does. When they leave a turn open, though Codex's window has said for 3 s
  that it waits for a prompt, the turn failed, as when it was interrupted or the message was not taken: `error` has what
  the window says of it after a `■`, or else that it says nothing, and not what else stands there: what a command
  printed is set in there, unless someone turns raw output mode on in that window, or a command prints about a window's
  width of spaces and then a `■` with a URL. A `Stop` hook of the user's that has Codex work on comes after the harness
  has told of the turn as over; the thread is `working` again with its next step.
- **Helpers under it.** A thread settles only when no helper under it works or ended its turn within the last 10 s, and
  its window then shows that it waits for a prompt. Until then it is `helpers_working`. Such a helper's report can start
  another turn, with Codex's `wake_on_agent_messages`, which is off by default, and no hook tells of that turn before
  its first step. Nor does one tell that such a helper was given another task: it counts as at work from its first step
  in it.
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

A thread that Codex starts beside this one, with its window's own tool, counts as a helper under it. Names are then sure
only for helpers known to be this thread's own. If another is interrupted by name, one of the thread beside it or one
whose starter is not known, that is not told: it counts as at work, and holds the thread, until a halt.

## What a halt ends

Interrupting Codex would leave its commands running, so a halt ends the whole terminal session, by harness-kit's
[keeper](../kit/HARNESS.md#lifecycle): Codex, its helpers and MCP servers, and every process they started, detached
(`setsid`, `nohup`, a double fork) or not. It says done once none is left. So does `stop`, and the same happens if Codex,
the terminal or the harness is killed.

Not ended: work handed to something that already ran, which Codex did not start. That is a `systemd` or `launchd` job, a
`cron` or `at` entry, a container, a window in a tmux server that was there before, or anything on another machine. Nor
is anything undone.

To stop only one helper under a thread, ask the thread for it with `thread_send`.

Codex runs with `--no-daemon`: in a server shared with the user's other sessions, a halt could end theirs, or miss some
of its own.

## Claude Code

It is driven the same way: `claude --dangerously-skip-permissions`, a turn at a time by its hooks, `claude --resume ID`
after a halt or for other options.

- **Settings.** The user's own apply: `settings.json`, `CLAUDE.md`, MCP servers, hooks. For its start alone the harness
  gives it a file with `--settings`, in the session's folder and for the user's eyes only: its hooks, no suggestions in
  the row for messages, no agents that go on without it, and no going on by itself once a usage limit is over.
- **What it asks before all else.** Claude Code asks its user once whether they accept that mode, and for each
  repository they do not trust yet whether it may work there (a folder above covers plain folders, but no repository in
  it). The harness never answers that by itself, and sets nothing aside that would ask: a start fails with the question.
  The user answers it by running `claude` there, or in a session of its own whose policy has `setup`: `agent_setup`
  gives the question in Claude Code's words, and `agent_setup_answer` takes one of its choices, which Claude Code then
  keeps among the user's settings. Enter is pressed only on the choice seen marked in the question seen; between that
  look and the key a gap stays, in which the window may change. A question whose top is not in the window is not known,
  and nothing is pressed. A question that nobody answers keeps its Claude Code until the next `agent_setup` or `stop`.
  Logging in is for `claude auth login`.
- **Models.** From what its own picker is made of, asked for as an SDK does, with no prompt sent. The short names are
  the latest of a kind, and its hooks tell a thread's model by the whole one. Only they tell the effort, with a turn's
  first step or its end. One that the model does not have is taken as another without a word: then the thread says so.
- **Messages.** One of more than a few lines is told to its model as pasted from somewhere else, as is any that its user
  pastes. In a trial it was followed all the same where it was the whole message. In a short one a tab becomes spaces.
  One that begins with `!` or `/` is refused, as for Codex, and so is one that begins as Claude Code's own do
  (`<task-notification>`), whatever unseen characters stand before it. What someone typed in its window and has not
  entered is not seen if the cursor stands at its start. One that holds such a mark of Claude Code's itself has no
  `entry`.
- **Questions.** It asks with `AskUserQuestion`, and in plan mode by `ExitPlanMode`: hooks give it the answer. After a
  `Yes` to a plan it reads the plan's file anew, which may have changed since. Even in this mode it does some things
  only if allowed, such as removing a home folder or what the user's own settings keep for a person: that is a
  `permission`. The same question stands in its window meanwhile. **Claude Code may say no by itself after two minutes
  where a removal is dangerous**, though `until_ms` gives the hour that the harness would wait: then the question is not
  asked any more. What is asked of a person in any case, as some tools of MCP servers are, stays in the window though a
  `Yes` was given here, and so does a form of such a server: the thread `asks`, with its `window`.
- **Helpers.** It names each in the answer to the call that starts it, tells when one is over, and wakes itself with its
  report: the thread is `working` again with that as its `prompt`. One that is gone without a word is told by the next
  end of a turn. Of the one with which it reads web pages (`web-fetch`) no hook tells the start or the end: it is over
  with the answer to its call, or with the turn. It stops other things by the same tool as a helper: a step that stops a
  command in the background does `other`, but one that stops a monitor in the turn that began it says `helper`.
- **What a turn leaves running.** A command in the background, a monitor or a schedule does not hold the thread up, as a
  server never ends: it is `settled`, and `left` has each with its `id`, its `kind` and `what` it is. Any of them may
  wake the thread, which then works on by itself, and a wait tells of that turn too. So an answer such as "I'll wait for
  the tests" is not the last one while they are in `left`. Of more than 20 of them `left_more` says how many are
  missing. A halt ends them. Only Claude Code tells this: a thread of Codex may have left a server running though it has
  no `left`.
- **Commands and edits.** The `result` of a command is what it printed, and after that its errors. The `input` of an
  edit is a line with the file's name, then what goes, each line with `-`, and what comes, with `+`. That is no diff:
  it may begin and end within a line, and where a file is written anew only what comes is known. An edit that Claude
  Code refuses before it makes it, such as of a text that is not in the file, is no step: no hook tells of it, and only
  the answer may. Take the name from `files`, not from that line. What else an edit's call or a command's result says,
  except what is false, null or empty, is in `more`, such as `replace_all`, `backgroundTaskId` or `interrupted`. That
  is JSON as a text, which may be cut like the others, and is none then: to parse it, take it from `thread_record`, as
  `thread_read` has 300 bytes of it. With `persistedOutputSize` and `persistedOutputPath` there, the command printed
  that much, `result` has only the beginning, and that file the whole output.
- **Ends.** Its hooks tell of a turn that failed and of one that a person interrupted in the window.

## Building

From the repository's root:

```sh
cargo build --profile harness --locked -p agent-harness -p tty-harness   # target/harness
make check-harnesses
```

The tests drive the built harness against stand-ins for both (`tests/fake`, Python 3.11 or later). It was last tried
against the real Codex 0.180.0 and the real Claude Code 2.1.358, each on Linux with all rights. Claude Code ran a
command, asked a question, had a helper's report, fetched a page, followed a long message, was woken by a background
command, and went on after a halt with another effort. Of its own, a `permission` was seen only without
`--dangerously-skip-permissions`, and a plan not at all. By `agent_setup` and `agent_setup_answer` a person answered
whether a new repository is trusted: first no, upon which it ended, then yes, to which the mark had to be moved, and
after that it asked nothing. The warning of that mode was answered only in Claude Code itself, by the person's account
with the same keys. A usage limit was seen of neither: what they say then is from Claude Code's docs and Codex's source.
`sha2` makes the hooks' hashes, `jiff` knows the local time that a limit is told in, and `rustix` waits on several
descriptors.
