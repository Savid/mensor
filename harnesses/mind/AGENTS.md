# mind-harness

Follow harness-kit's `HARNESS.md` and `AGENTS.md`: mechanism, not policy; stop when a decision might change; bound
every input and every wait; no `unsafe`, no `unwrap` or `expect` outside tests. No polling: a wait blocks on the
mind's event stream, read a bounded event at a time on a thread of its own. Its one wakeup is a look at the mind's
state after `QUIET` without an event, because a hand that leaves is in no item of the history.

The harness asks, waits, reads and interrupts; it never creates, ends or configures a mind. The policy is the host
and a default mind. `MIND_TOKEN` is read once when the daemon starts and goes to `curl` on its standard input, not in
its arguments.

A turn's end is read from the history as the mind itself tells it (`crates/mind`'s `next`): keep the two in step.

| File | What |
|---|---|
| `src/lib.rs` | The commands, the policy, the harness the daemon serves, and how a turn's end is told |
| `src/api.rs` | The minds API through `curl`: requests by a deadline, retried, answers read to a bound, and a history's events as they come |
| `src/history.rs` | A mind's history items, read as they come, and each as a line |
| `tests/fake/` | A fake host on a loopback port: minds in memory, their histories as events, every request recorded, failures on demand |
| `tests/minds.rs` | The harness against it, and the built binary against harness-kit's conformance check |
| `tests/serve.rs` | The harness against a real `mensor serve` with a fake model: `make test-mind` |

Gates: `make check-harnesses` from the repository's root. A test stays only if a plausible bug in the code would fail
it.
