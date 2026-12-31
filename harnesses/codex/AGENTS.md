# codex-harness

Follow harness-kit's `HARNESS.md` and `AGENTS.md`: mechanism, not policy; stop when a decision might change; bound
every input and every wait; no `unsafe`, no `unwrap` or `expect` outside tests.

Codex is told by keys and read by its hooks. Its server is asked only for what no hook tells of the agents under a
thread, and to stop one of them. Codex's own files are not read: it says that their form may change. The screen is read
only for what no hook tells: that Codex is ready, that a turn ended without an answer, that a helper's report started
none, and that it asks its user something. Never read an answer off the screen, and never give one there that Codex
would save among the user's settings.

The hooks only tell. They print nothing, succeed always, and are the only ones whose trust is given.

| File | What |
|---|---|
| `src/lib.rs` | The commands, and the command line Codex is started with |
| `src/hooks.rs` | The hooks' settings and trust, the program Codex runs at each, and the daemon's side that hears it |
| `src/thread.rs` | One thread, as its hooks tell of it |
| `src/record.rs` | The numbered entries of all that a thread and its agents did |
| `src/server.rs` | What is asked of the server behind a thread's window |
| `src/terminal.rs` | The tty-harness session that a thread's Codex runs in |
| `tests/fake/codex` | A stand-in for Codex, which does what 0.180.0 was seen to do |
| `tests/threads.rs` | The built harness against it, and harness-kit's conformance check |

Gates: `make check-harnesses` from the repository's root. Before a newer Codex is relied on, try the real one: a prompt,
a message into the running turn, an agent that starts another, a halt of one of them, a halt of the thread with something
detached, and a message after it. A test stays only if a plausible
bug in the code would fail it.
