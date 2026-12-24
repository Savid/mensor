# wire-harness

Follow harness-kit's `HARNESS.md` and `AGENTS.md`: mechanism, not policy; stop when a decision might change; bound
every input and every wait; no `unsafe`, no `unwrap` or `expect` outside tests. The policy says where relays listen and
connect.

**The relay must not make the bug its caller hunts.** What a connection's threads read is what they write. The parsers
only read along: a mistake in one spoils the record, never the bytes. Two things alone hold a request's head back until
it is whole: a rule that may yet take it, and the `Host` an `https://` server is given. Whatever else would change what
passes, or when, belongs to a rule.

No command waits for a connection's threads, nor holds the state while it waits: one of them may be blocked on a peer
that reads nothing. A rule acts only while it is still set, under the state's lock.

A close stays a close and a reset a reset, each way. A reset after N bytes waits until those have arrived, since a
reset drops what has not (`End::arrive`).

No credential's value is shown, logged or written. `src/hide.rs` decides by the names of headers and query parameters,
and hides the same values where a body repeats them. A new place that shows what passed goes through it.

| File | What |
|---|---|
| `src/lib.rs` | The commands, the policy, and what each command does |
| `src/relay.rs` | A connection's two threads: what passes, what is recorded, and a rule acting on it |
| `src/net.rs` | The two sockets: blocking reads and writes a cut or a hold wakes, TLS to the server, resets |
| `src/record.rs` | The exchanges, the rules and the open connections, and waiting for them to change |
| `src/http.rs`, `src/frames.rs` | Where HTTP/1.1 messages and WebSocket messages begin and end, however split |
| `src/hide.rs`, `src/inflate.rs`, `src/view.rs` | What is shown: without credentials, unpacked, as text |
| `tests/relay.rs` | Clients and servers on the loopback: that no rule changes nothing, and what each rule does |
| `tests/binary.rs` | The built binary: the contract, TLS, and no credential in a reply or a file |

Gates: `make check-harnesses` from the repository's root. After a change to `src/relay.rs`, `src/net.rs` or
`src/http.rs`, soak the property too: `PROPTEST_CASES=5000 PROPTEST_RNG_SEED=$RANDOM cargo test -p wire-harness`. A test
stays only if a plausible bug in the code would fail it.
