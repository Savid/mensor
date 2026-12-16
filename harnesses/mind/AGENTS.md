# mind-harness

Follow harness-kit's `HARNESS.md` and `AGENTS.md`: mechanism, not policy; stop when a decision might change; bound
every input and every wait; no `unsafe`, no `unwrap` or `expect` outside tests; no polling but `wait`'s looks at a
mind's state and history, each reading on from where the last stopped.

The harness asks, waits, reads and interrupts; it never creates, ends or configures a mind. The policy is the host
and a default mind. `MIND_TOKEN` is read once when the daemon starts and goes to `curl` on its standard input, not in
its arguments.

A turn's end is read from the history as the mind itself tells it (`crates/mind`'s `next`): keep the two in step.

| File | What |
|---|---|
| `src/lib.rs` | The commands, the policy, the harness the daemon serves, and how a turn's end is told |
| `src/api.rs` | The minds API through `curl`: requests by a deadline, retried, answers read to a bound |
| `src/history.rs` | A mind's history items, read as they come, and each as a line |
| `tests/fake/` | A fake host on a loopback port: minds in memory, every request recorded, failures on demand |
| `tests/minds.rs` | The harness against it, and the built binary against harness-kit's conformance check |
| `tests/serve.rs` | The harness against a real `mensor serve` with a fake model: `make test-mind` |

Gates: `make check-harnesses` from the repository's root. A test stays only if a plausible bug in the code would fail
it.
