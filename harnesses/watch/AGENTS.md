# watch-harness

Follow harness-kit's `HARNESS.md` and `AGENTS.md`: mechanism, not policy; stop when a decision might change; bound
every input and every wait; no `unsafe`, no `unwrap` or `expect` outside tests; no polling.

A source is any command, never one the harness knows by name: nothing here is about Kubernetes, Docker or a log's
format. What is told apart in a line is only its numbers and ids (`shape` in `src/digest.rs`), and patterns are matched
on the lines themselves, never on what a digest makes of them.

What a probe says is of the time its run began, never of the time it ended: a wait for what is so now counts only runs
that began after it did.

A reply never implies more than was looked at. A wait that says nothing matched has passed every line there was, and one
that says all was steady looked at sources that were up. What is skipped, dropped or cut is named in the reply, and a
line that matches is never passed without being shown or counted.

Each source's command leads a session of its own, through `setsid`, by which all it started is found when that one
source is ended. When the harness's session ends, harness-kit ends what is left: `stop` only gives the sources time to
end by themselves. A source's pid is signalled only under the timeline's lock and while the source is `On`: it is reaped
after that, and may then be another's.

What a wait changes of the timeline is undone when nobody took its reply: all of it is in `State::before`.

| File | What |
|---|---|
| `src/lib.rs` | The commands, the policy, and all of them but `wait` |
| `src/wait.rs` | `wait`: what it passes, what stops it, and what it tells |
| `src/timeline.rs` | Each source's lines and state, and the thread that follows it and starts it again |
| `src/process.rs` | One run of a command: started, read until it has exited, and ended with what it left; and whether its output has all been read |
| `src/lines.rs` | Output as lines, without escapes, each bounded |
| `src/digest.rs` | Lines counted by kind, and which kinds are new |
| `tests/sources.rs` | The harness over real `sh` commands, the built binary against harness-kit's conformance check, and its `stop` |

Gates: `make check-harnesses` from the repository's root. A test stays only if a plausible bug in the code would fail
it.
