# mensor-harness

Follow harness-kit's `HARNESS.md` and `AGENTS.md`: mechanism, not policy; stop when a decision might change; bound
every input and every wait; no `unsafe`, no `unwrap` or `expect` outside tests. No command takes a field named
`hand`: the mind gives every tool one, and `mensor hand` refuses a harness that takes it.

It runs mensor as a program, `mensor serve`, `mensor token` and `mensor hand`, and asks the host over HTTP through
minds-client: it never links `crates/`. Every limit is the owner's policy: a request names a hand and a model, and is
refused with nothing done unless the policy names them. Nothing that costs money or reaches the machine comes from a
request.

The host's token is made in the daemon's memory after it closes itself (`undumpable` in `src/lib.rs`), and is never
written to a file, an argument or a log. Every process it starts loses the environment's credentials (`cleared` in
`src/deployment.rs`) and is given only what is set there. The host and hands are started through `setpriv --pdeathsig
TERM` (`orphan_proof`), so they end with the daemon however it ends; the host stays in the daemon's process group, and
each hand leads its own, so a SIGKILL of that group never stops a hand before its harnesses' sessions.

The watch socket is the one thing served beside the kit's request loop: on threads of its own, each read and write
with a deadline, forwarding only the reads `asked` allows. It never returns, logs or writes the token.

`socket_too_long` mirrors where `crates/mensor`'s hand keeps a harness's session, and hand-host's bound on its socket:
change them together.

| File | What |
|---|---|
| `src/lib.rs` | The commands, the harness the daemon serves, and what `mind_make` and `mind_end` do |
| `src/policy.rs` | The policy's fields, read, and what makes one that cannot run |
| `src/deployment.rs` | The host and the hands: started, waited on until they answer or join, and stopped |
| `src/watch.rs` | The watch socket: read-only requests forwarded to the host with its token, on threads of their own |
| `tests/policy.rs` | The binary against harness-kit's conformance check, and what it refuses before it starts anything |
| `tests/serve.rs` | A real `mensor serve`, `mensor hand` and tty-harness with a scripted fake model, and the harness run by a real `mensor hand`: `make test-mensor-harness` |

Gates: `make check-harnesses` from the repository's root. A test stays only if a plausible bug in the code would fail
it.
