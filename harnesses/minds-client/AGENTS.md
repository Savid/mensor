# minds-client

The minds of a mensor host, asked as mind-harness and mensor-harness ask them: a library on the harnesses' side, never
a harness of its own. Follow harness-kit's `HARNESS.md` and `AGENTS.md`: bound every input and every wait; no
`unsafe`, no `unwrap` or `expect` outside tests. No polling: a wait blocks on the mind's event stream, read a bounded
event at a time on a thread of its own. Its one wakeup is a look at the mind's state after `QUIET` without an event,
because a hand that leaves is in no item of the history.

It never reaches `crates/`: it speaks the minds API over HTTP, through `curl`. A token goes to `curl` on its standard
input, not in its arguments.

A turn's end is read from the history as the mind itself tells it (`crates/mind`'s `next`): keep the two in step.

| File | What |
|---|---|
| `src/lib.rs` | The commands that ask a mind, their replies, and how a turn's end is told |
| `src/api.rs` | The minds API through `curl`: requests by a deadline, retried, answers read to a bound, and a history's events as they come |
| `src/history.rs` | A mind's history items, read as they come, and each as a line |

Its tests are its harnesses': `harnesses/mind/tests` against a fake host and a real one, and `harnesses/mensor/tests`
against a real one. Gates: `make check-harnesses` from the repository's root.
