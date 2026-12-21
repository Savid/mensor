# mind-harness

Follow harness-kit's `HARNESS.md` and `AGENTS.md`: mechanism, not policy; stop when a decision might change; bound
every input and every wait; no `unsafe`, no `unwrap` or `expect` outside tests. No polling: a wait blocks on the
mind's event stream, read a bounded event at a time on a thread of its own. Its one wakeup is a look at the mind's
state after `QUIET` without an event, because a hand that leaves is in no item of the history.

The harness asks, waits, reads and interrupts; it never creates, ends or configures a mind. The policy is the host
and a default mind. `MIND_TOKEN` is read once when the daemon starts and goes to `curl` on its standard input, not in
its arguments.

How a mind is asked (keyed prompts, a turn's end, the event stream) is minds-client's (`harnesses/minds-client`),
which mensor-harness shares. This crate holds the policy and which mind a command acts on: change the asking there,
and keep these tests passing unchanged.

| File | What |
|---|---|
| `src/lib.rs` | The policy, the default mind, and the harness the daemon serves over minds-client |
| `tests/fake/` | A fake host on a loopback port: minds in memory, their histories as events, every request recorded, failures on demand |
| `tests/minds.rs` | The harness against it, and the built binary against harness-kit's conformance check |
| `tests/serve.rs` | The harness against a real `mensor serve` with a fake model: `make test-mind` |

Gates: `make check-harnesses` from the repository's root. A test stays only if a plausible bug in the code would fail
it.
