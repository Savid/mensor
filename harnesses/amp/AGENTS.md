# amp-harness

Follow harness-kit's `HARNESS.md` and `AGENTS.md`: mechanism, not policy; stop when a decision might change; bound
every input and every wait; no `unsafe`, no `unwrap` or `expect` outside tests; no polling but `thread_wait`'s looks
at a thread's metadata, which the API gives nothing to block on for a token (its event stream is for Sign in with Amp
only).

The policy is the caller's: the projects, orb sizes, models, sandbox, labels and preamble a thread may use, and how
many threads, arrive with `--policy` when the daemon starts; a request only picks among them. Never add a default
project or preamble, and never let a thread be made visible to anyone but the key's owner.

The key (from the file `AMP_API_KEY_FILE` names, else `AMP_API_KEY`) is read once when the daemon starts and goes to
`curl` on its standard input, never in an argument, any child's environment, a reply, the ledger or the log;
`Api::scrub` cuts it out of whatever Amp or `curl` answers. A test checks each.

| File | What |
|---|---|
| `src/lib.rs` | The commands, the policy, the harness the daemon serves: start, send, wait, read, halt, list |
| `src/api.rs` | The Threads API through `curl`: requests by a deadline, retries, statuses, the key kept out of sight |
| `src/ledger.rs` | The threads this session started, in `ledger.json`: keys, labels, idempotency ids |
| `src/messages.rs` | A thread's messages: whether the agent answered the last one sent, and its answer, cut to a bound |
| `src/time.rs` | RFC 3339 timestamps and the wall clock, to tell a state reported before a message from one after |
| `tests/fake/` | A fake Amp on a loopback port: threads in memory, every request recorded, failures and delays on demand |
| `tests/threads.rs` | The harness against it, and the built binary against harness-kit's conformance check |

Gates: `make check-harnesses` from the repository's root. A test stays only if a
plausible bug in the code would fail it.
