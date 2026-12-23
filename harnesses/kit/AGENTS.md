# Repository guidance

The harness contract (`HARNESS.md`) and the crate every harness builds on. Read `HARNESS.md` first: a change to the
kit that changes the contract changes `HARNESS.md` in the same commit, and `conformance` checks what it says.

- Keep it generic: nothing here names an environment, a harness built on it, or any caller.
- Hard cutover: one current API, no shims or deprecated aliases. Cut what has no user.
- `#![forbid(unsafe_code)]`; no `unwrap` or `expect` outside tests; std, serde, serde_json and rustix (`process` and `fs`) only.
- No async, no polling, no idle wakeups; the monotonic clock for durations; fixed buffers reused across requests.
- Small, flat modules. Comments say what code does or why a constraint exists.

Verify with `make check-harnesses` from the repository's root.
