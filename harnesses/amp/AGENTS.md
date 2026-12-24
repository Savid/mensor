# amp-harness

Follow harness-kit's `HARNESS.md` and `AGENTS.md`: mechanism, not policy; stop when a decision might change; bound
every input and every wait; no `unsafe`, no `unwrap` or `expect` outside tests; bounded probes only within `thread_wait` and
`thread_halt --until-idle`. A personal token has no blocking event stream. Never retry an ambiguous
interrupt. Only the sustained stop can interrupt resumed work.

The policy is the caller's: the sandbox, labels, preamble and counts arrive with `--policy` when the daemon starts.

| File | What |
|---|---|
| `src/lib.rs` | The commands, the policy, the harness the daemon serves: start, send, wait, read, halt, list |
| `src/tree.rs` | One-shot and sustained stops, parent verification and bounded discovery of descendant orbs |
| `src/api.rs` | The Threads API through `curl`: requests by a deadline, retries, statuses |
| `src/ledger.rs` | The threads this session started, in `ledger.json`: keys, labels, idempotency ids |
| `src/messages.rs` | A thread's messages: whether the agent answered the last one sent, and its answer, cut to a bound |
| `src/time.rs` | RFC 3339 timestamps and the wall clock, to tell a state reported before a message from one after |
| `tests/fake/` | A fake Amp on a loopback port: threads in memory, every request recorded, failures and delays on demand |
| `tests/threads.rs` | The harness against it, and the built binary against harness-kit's conformance check |

Gates: `make check-harnesses` from the repository's root. A test stays only if a
plausible bug in the code would fail it.
