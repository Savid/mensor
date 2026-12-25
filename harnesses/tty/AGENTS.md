# tty-harness

Follow harness-kit's `HARNESS.md` and `AGENTS.md`: mechanism, not policy; stop when a decision might change; never
answer a prompt; bound every input and every wait; no `unsafe` but the one in `src/pty.rs` that resets the signals a program inherits, no `unwrap` or `expect` outside tests; no polling.

| File | What |
|---|---|
| `src/pty.rs` | The pseudo-terminal: spawn through `setsid -c`, read with a deadline, see what the program waits for, wait for exit on a pidfd, end the group |
| `src/shell.rs` | bash and zsh integration files, and reading OSC 133 and OSC 7 marks |
| `src/vt.rs`, `src/grid.rs` | The terminal emulator, and the screen it keeps |
| `src/keys.rs`, `src/guard.rs` | The key escapes of `send`, and the guard texts |
| `src/lib.rs` | The commands, their specs, the session the bounded loop drives, the facts |
| `tests/session.rs` | End to end against real shells, goldens and conformance |

Gates: `make check-harnesses` from the repository's root.
