# harness-kit

The harness contract ([HARNESS.md](HARNESS.md)) and the parts every harness shares. A harness is an observation and
execution adapter for one environment, such as a terminal program, a game, a phone screen or a browser. It decodes,
remembers, routes, executes bounded actions and reports, and never decides for its caller.

A harness implements `Harness` (`commands`, optionally `policy_spec`, `open(dir, policy)`, `handle`, `stop`) and calls
`harness_kit::cli::main::<H>()`. The kit gives it:

| Module | |
| --- | --- |
| `cli`, `daemon` | `<harness> [--dir D] [--json] [--policy JSON\|@FILE] COMMAND ...`, `request`, `schema`, `stop`, `serve`; a per-session daemon behind a 0600 socket |
| `policy` | The startup policy: given when the daemon starts, kept, and only tightened by requests (`Narrow`) |
| `spec` | Each command's fields and bounds, described once: the request check and the JSON Schema both come from it |
| `reply` | The envelope: `view`, `facts`, `stopped` (reason and detail), a bounded `trace`, and `media` |
| `bounded` | The loop every action runs: act, observe, judge, stop on done, change, guard or bound |
| `known` | `Known<T>`: seen, remembered, told or unknown |
| `guard`, `keys` | Guard texts, and the key escape syntax `\e \r \n \t \\ \xHH` |
| `vt`, `grid` | A VT100/xterm emulator of any size, with OSC capture, scrolled-off rows and query answers |
| `golden` | Golden files of observations, rewritten with `GOLDENS_WRITE=1` |
| `conformance` | `harness-kit-conformance <binary>` checks any harness against the contract |

`examples/echo-harness.rs` is the smallest harness on the kit; `cargo test -p harness-kit` runs the conformance check against it.

## Build and verify

From the repository's root:

```sh
make check-harnesses          # rustfmt, clippy and the tests of every harness, and the boundary
cargo test -p harness-kit     # the kit alone
```

The toolchain is pinned in the root's `rust-toolchain.toml`. Dependencies are std, serde, serde_json and rustix (process groups for `stop`, without `unsafe`).
