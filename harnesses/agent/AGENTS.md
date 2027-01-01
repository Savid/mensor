# agent-harness

Follow harness-kit's `HARNESS.md` and `AGENTS.md`: mechanism, not policy; stop when a decision might change; bound
every input and every wait; no `unsafe`, no `unwrap` or `expect` outside tests.

What holds for one agent only, its program's name too, is in its adapter: the trait `Agent` in `src/agent.rs`, which has
nothing that no agent uses yet. The commands, their descriptions and facts name no agent.

An agent is told by keys and read by its hooks. Its own files are not read: Codex says that their form may change. The
screen is read only for what no hook tells: that the agent is ready, that a turn ended without an answer, that a
helper's report started none, that it asks its user something, that a usage limit stopped it, whether the row for
messages is empty, and the effort it runs with. Never read an answer off the screen, and never give one there that the
agent would save among the user's settings, but for a choice that a person made, by `agent_setup_answer`.

Who started a helper, and its name, are said only where the hooks leave no other possibility. Never guess them, by time or
order either.

The hooks only tell. They print nothing, succeed always, and are the only ones whose trust is given. But one that asks
something is held, and prints the answer. Whatever goes wrong with it, it prints that there is none: never approve, and
never leave a question to a window where nobody is.

What an agent asks before it works is about its user's account, folders and rights. It is answered only by
`agent_setup_answer`, in a session that is for that alone, with the choice that it is given. Never add a default, a
timer that answers, a setting or a flag that would skip it.

What an agent offers at a usage limit is about its user's money and account. Never choose anything there, not even to wait.

What a thread does follows from its hooks and from looks at its window, at the time of each: that is decided in
`src/thread.rs`, and tested there without a terminal. `tests/threads.rs` is for what only the built programs show.

| File | What |
|---|---|
| `src/lib.rs` | The commands |
| `src/agent.rs` | What an agent is to the rest: the trait, and what its hooks say in words of no agent's own |
| `src/check.rs` | Whether an agent's program is there, new enough and logged in |
| `src/codex.rs` | Codex: its command line, settings and trust, its hooks, its window, its tools for helpers |
| `src/claude.rs` | Claude Code: the same |
| `src/setup.rs` | What an agent asks a person once, before it works |
| `src/hooks.rs` | The program an agent runs at each hook, and the daemon's side that hears it |
| `src/thread.rs` | One thread, as its hooks tell of it |
| `src/reset.rs` | When a usage limit is over, by an agent's words for that |
| `src/questions.rs` | What is asked, and the hooks that wait for an answer |
| `src/record.rs` | The numbered entries of all that a thread and its helpers did |
| `src/list.rs` | What the session's folder keeps of its threads once the daemon has ended |
| `src/helpers.rs` | The helpers under a thread, and which call started which |
| `src/terminal.rs` | The tty-harness session that a thread's agent runs in |
| `tests/fake/codex` | A stand-in for Codex, which does what 0.180.0 was seen to do |
| `tests/fake/claude` | One for Claude Code 2.1.358 |
| `tests/threads/claude.rs` | What is Claude Code's own, against that |
| `tests/threads.rs` | The built harness against it, and harness-kit's conformance check |

Gates: `make check-harnesses` from the repository's root. Before a newer Codex is relied on, try the real one: a prompt,
a message into the running turn, a helper that starts another and interrupts it, a halt with something detached,
and a message after it. A test stays only if a plausible
bug in the code would fail it.

Before a newer Claude Code is, try the same, and what would change there without a word:
- the report of a helper or a background command begins with `<task-notification>`, or it is taken for a person's message;
- a long message stands between `<pasted_content id="…">` lines, or it has no `entry`;
- the title begins with `✳` at rest and while a dialog stands, and the lines below a dialog say how to cancel or confirm:
  where neither holds, a question in mid-work is not seen, and the thread is `working` for good;
- a page is fetched by a helper of the kind `web-fetch`, or that stays at work, and the `Agent` call's answer has
  `status: completed`, or it ends with the turn, as interrupted;
- `Stop` lists `background_tasks` and `session_crons`.
