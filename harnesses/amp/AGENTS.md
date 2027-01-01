# amp-harness

Follow harness-kit's `HARNESS.md` and `AGENTS.md`: mechanism, not policy; stop when a decision might change; bound
every input and every wait; no `unsafe`, no `unwrap` or `expect` outside tests; no polling but the looks of
`thread_wait` and `thread_halt`. Never send an interrupt again unless a later look finds its thread at work.

`Amp::leads` is the border between this session's threads and the account's others: every command that names a thread
goes through it, and what cannot be read is refused. `Amp::mine` also takes the thread into the ledger; a halt does not.

The policy is the caller's: the sandbox, labels, preamble and counts arrive with `--policy` when the daemon starts.

| File | What |
|---|---|
| `src/lib.rs` | The commands, the policy, the harness the daemon serves: start, send, read, halt, list |
| `src/look.rs` | One look at a thread, and the wait, which looks until one settles |
| `src/state.rs` | What a thread does, and how its turn stands by Amp's report, its messages and the threads under it, with no requests |
| `src/api.rs` | The Threads API through `curl`: requests by a deadline, retries, statuses |
| `src/halt.rs` | Stopping threads and all under them: look, interrupt, look again |
| `src/tree.rs` | Which thread started which, by the parents Amp gives |
| `src/ledger.rs` | The threads this session started, in `ledger.json`: keys, labels, idempotency ids |
| `src/messages.rs` | A thread's messages: whether the agent answered the last one sent, and its answer, cut to a bound |
| `src/story.rs` | What its messages tell beside the answer: who sent a prompt, the steps taken, the files handled |
| `src/time.rs` | RFC 3339 timestamps and the wall clock, to tell a state reported before a message from one after |
| `tests/fake/` | A fake Amp on a loopback port: threads in memory, every request recorded, failures and delays on demand |
| `tests/threads.rs` | The harness against it, and the built binary against harness-kit's conformance check |

Gates: `make check-harnesses` from the repository's root. A test stays only if a
plausible bug in the code would fail it.
