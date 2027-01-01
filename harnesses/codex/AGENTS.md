# codex-harness

Follow harness-kit's `HARNESS.md` and `AGENTS.md`: mechanism, not policy; stop when a decision might change; bound
every input and every wait; no `unsafe`, no `unwrap` or `expect` outside tests.

Codex is told by keys and read by its hooks. Codex's own files are not read: it says that their form may change. The
screen is read only for what no hook tells: that Codex is ready, that a turn ended without an answer, that a helper's
report started none, and that it asks its user something. Never read an answer off the screen, and never give one there
that Codex would save among the user's settings.

Who started a helper, and its name, are said only where the hooks leave no other possibility. Never guess them, by time or
order either.

The hooks only tell. They print nothing, succeed always, and are the only ones whose trust is given.

| File | What |
|---|---|
| `src/lib.rs` | The commands, and the command line Codex is started with |
| `src/hooks.rs` | The hooks' settings and trust, the program Codex runs at each, and the daemon's side that hears it |
| `src/thread.rs` | One thread, as its hooks tell of it |
| `src/record.rs` | The numbered entries of all that a thread and its helpers did |
| `src/helpers.rs` | The helpers under a thread, and which call started which |
| `src/terminal.rs` | The tty-harness session that a thread's Codex runs in |
| `tests/fake/codex` | A stand-in for Codex, which does what 0.180.0 was seen to do |
| `tests/threads.rs` | The built harness against it, and harness-kit's conformance check |

Gates: `make check-harnesses` from the repository's root. Before a newer Codex is relied on, try the real one: a prompt,
a message into the running turn, a helper that starts another and interrupts it, a halt with something detached,
and a message after it. A test stays only if a plausible
bug in the code would fail it.
