# mensor

An agent as a mind with hands, in Rust. `mensor serve` hosts minds,
`mensor hand` runs a hand that dials one, and `mensor run` does both in one
process. `crates/cloudflare` runs a mind and a hand of its own as a Durable
Object, which other hands dial. `README.md` says what a mind and a hand are, and `docs/protocol.md`
what they say to each other.

## Commands

`make help` lists every target.

```bash
make check    # fmt-check, lint, test, deny and boundary, over mensor and the harnesses: a change is done when this exits 0
make check-mensor       # fmt-check, deny and boundary, with lint and test (test-tty, test-mind and test-mensor-harness too) over mensor's crates only
make check-harnesses    # fmt-check, deny and boundary, with lint and test over the harnesses only, test-mind and test-mensor-harness too
make fmt      # rustfmt
make lint     # clippy on every target and feature (the pure crates for wasm and what runs on a Mac for macOS too), pedantic, the docs, and shellcheck on every script: warnings refused
make test     # every native test, the end-to-end ones, the real tty-harness, and mind-harness and mensor-harness against a real mensor, included
make deny     # cargo-deny: advisories, licences, duplicate versions, sources
make tools    # installs the pinned cargo-deny and worker-build
make build    # target/release/mensor, mensor-mind and mensor-hand
make image    # the image, from the root Dockerfile, for this machine's arch (needs Docker)
make test-cloudflare    # builds the worker and runs it on workerd under wrangler (needs Node)
make test-postgres      # the Postgres store, and the end-to-end tests over it, in Docker (needs Docker)
make test-tty           # the hand against the real tty-harness, built from harnesses/tty (in make check)
make test-mind          # mind-harness against a real mensor serve, built from crates/mensor (in make check)
make test-mensor-harness  # mensor-harness running a real mensor deployment with a tty-harness hand, built from this repo (in make check)
make test-macos         # what needs a Mac: the hand's commands, harness-kit, tty-harness, desktop-harness and agent-harness on it, without display access, and the harnesses' build
make test-macos-screen  # desktop-harness on a disposable Mac's screen: CI's (needs sudo)
make test-desktop       # desktop-harness on isolated Wayland and X11 displays in Docker
make build-harnesses    # the harnesses' binaries, at target/harness
make build-android      # android-harness, static aarch64, for the phone
```

`make test-cloudflare` is not part of `make check`: run it after changing
`crates/cloudflare` or any pure crate, all of which the worker builds on.
Nor is `make test-postgres`: run it after changing `crates/store-postgres`,
the `Store` trait or its suite (`crates/mind/src/suite.rs`), or how
`crates/mensor` picks its store.
While iterating, test the crate you touched: `cargo test -p mensor-mind`.
After changing `harnesses/desktop`, also run `make test-desktop` in Docker.
CI runs each of them for a change that needs it.

## Layout

- `crates/protocol`, `mind`, `hand`, `model`, `api` and `object` are pure:
  no I/O, no clock, no randomness, no Tokio, and they build for
  `wasm32-unknown-unknown`. A decision goes there, as a function of what it
  is given, and is tested there.
- The hosts (`crates/mind-host`, `hand-host` and `cloudflare`) own the
  tasks, sockets and files, and perform what the pure crates decide, in the
  order given: never send what is not stored, and never store a fork before
  its children exist.
- A capability implements `mensor_hand::Capability`, names its operations
  and bounds its own output.
- `crates/api` holds the HTTP bodies both hosts serve, and who may ask
  (`src/access.rs`): neither host declares a shape or a check of its own.
- A protocol change updates `docs/protocol.md`, `crates/protocol`, both
  hosts and `examples/`.
- `make check` does not run `examples/`. A change to a message, flag or
  endpoint an example uses updates it, and runs it as its README says.
- What every store does is a test in `crates/mind/src/suite.rs`, which
  `mensor_mind::store_suite!` runs over each store. A test of one store's
  own rows stays in its crate.
- `crates/mind`, `mind-host`, `hand-host`, `model`, `store-sqlite`,
  `store-postgres`, `mensor` and `cloudflare` each have an `AGENTS.md` with
  their own rules. Read it before changing that crate.

## Harnesses

- `harnesses/` holds harness-kit (`kit`, with the contract in `HARNESS.md`)
  and the harnesses built on it: `tty`, `watch`, `android`, `desktop`, `browser`, `amp`,
  `agent`, `mind` and `mensor`. Each is a program mensor runs through `--harness`, not a library it
  links. `minds-client` is the library `mind` and `mensor` share to ask a host's
  minds.
- Neither side depends on the other: `make boundary` checks both, over
  every dependency a crate reaches with every feature on, the relative
  paths a tracked file names, and symlinks. It does not catch a path built
  at compile time, by `concat!` or a build script: do not build one. A
  package's side is its folder, `crates/` or `harnesses/`, never its name.
- `shared/` holds what either side may use and neither can own: a leaf crate
  that reaches neither side, small and generic. `coalition`, a macOS job ended
  with all it started, is the only one: the hand's commands run in it, and a
  harness's daemon. Prefer a copy of a few lines to another.
- The two sides share one lock, toolchain and `deny.toml`, so a harness
  that adds a second version of a crate mensor uses fails `make deny`.
- `test-tty`, in `check-mensor` but not `check-harnesses`, builds
  tty-harness to run the hand against: the one use of a harness by mensor,
  at test time only. CI runs `check-mensor` for a change to `harnesses/tty`
  or `harnesses/kit` too: run `make test-tty` after one. `test-mind` and
  `test-mensor-harness`, in both, build mensor to run mind-harness against a
  real host, and mensor-harness running a deployment of its own: the uses of
  mensor by a harness. Only mensor-harness runs it outside its tests, as a
  program.
- The browser and Android page tests need `CHROMIUM_BIN`. The Android page
  tests also use `timeout`. The tty tests need zsh and `make lint` needs
  shellcheck. CI provides these.
- A harness follows its own `AGENTS.md` and `README.md` too. It takes the
  workspace lints, and is built with `--profile harness` (opt-level 3),
  not the size-built release profile.
- A plain `cargo build` or `cargo test` covers mensor's crates only. Reach
  a harness with `-p`, or `make check-harnesses`.

## Dependencies and CI

- The release profile is built for size. Before adding a dependency, compare
  `target/release/mensor*` with and without it.
- `deny.toml` is what `make deny` holds dependencies to. A new licence must
  be permissive. A second version of a crate fails until it is fixed or its
  older version joins `skip` with the reason.
- `.github/workflows/ci.yml` runs only the jobs a change needs: its
  `changes` job matches the files a PR changes, or on master those changed
  since the last release, to `make check-mensor`, `check-harnesses`,
  `test-desktop`, `test-macos`, `test-cloudflare`, `test-postgres`,
  `build-android`, the static binaries, the image, and actionlint and
  zizmor. A new folder, or a crate the worker or a store comes to build on,
  joins its patterns. A job that is skipped counts as passed.
- Only a change to desktop-harness's own code, `shared/coalition`, the hand's
  commands, harness-kit, tty-harness, agent-harness, how a binary is stopped or
  the toolchain waits for a Mac. `make lint` checks what runs there on Linux,
  for any change.
- Actions are pinned by commit, tools by version, and the images a release
  is built from by digest. cargo-deny's version is in the `Makefile` and in
  `.github/actions/setup-rust`: change both.
- A release is a `vX.Y.Z` tag on a commit CI passed on master.
  `.github/workflows/release.yml` checks that it did, builds the binaries
  (`binaries.yml`, which CI runs too), publishes them in a GitHub Release
  and the image built from them to `ghcr.io/savid/mensor`, and attests the
  tarballs and the image. Nothing is published from a machine. See
  `docs/releasing.md`.
- The root `Dockerfile` is the one image. Its header says how it gets the
  same static binary whether built from the repo or for a release.
- MCP is not wanted here, in any form. A capability is a Rust trait.

## Rust

- No `unsafe`, except glibc's `malloc_trim` in `crates/mensor/src/host.rs`,
  what tty-harness does to a program's session and signals before it execs, in
  `harnesses/tty/src/pty.rs`, and the calls into macOS that find and signal a
  job's processes, run its first, name its user's folder and set a process's
  environment, in `shared/coalition/src/sys.rs`. Add no other without asking.
- Fix a lint rather than suppress it. A suppression is
  `#[expect(<lint>, reason = "why")]` on one item. The lints allowed
  everywhere are in the root `Cargo.toml`.
- An error a caller tells apart is a `thiserror` enum. Only `crates/mensor`
  and the hosts' HTTP problems word an error for a person.
- Log with `tracing`, with fields. The worker logs with `console_*!`.
- TLS uses ring: a host, and any test that makes a client, installs it first.

## Tests

- Test behaviour through the public API, and name a test for what it shows:
  `a_hand_that_restarts_makes_only_its_own_calls_unknown`. Private code may
  be tested in its own module.
- Wait in a test by polling, as `eventually` does. Sleep only to show that
  something does not happen.
- Tests that run commands use a `tempfile` directory.
- A test earns its place by catching a change in behaviour a user or a host
  relies on. One claim each: a second test of the same claim, a test of a
  dependency, a `Debug` format or a constant, or of code that is gone, goes.
- Decide in a pure crate and test it there; an end-to-end test proves only
  the wiring between the pure crate, the host and the hand.
- Where an invariant holds for any input or any order of inputs, state it
  as a property with `proptest`: 256 cases from `PROPERTY_SEED`, the same
  each run, nothing persisted, unless `PROPTEST_CASES` or
  `PROPTEST_RNG_SEED` say otherwise for a soak. The mind's is the stateful
  `whatever_a_host_does_in_whatever_order_the_mind_keeps_its_word`: extend
  it when a claim holds for every order. A behaviour of one order stays an
  example test, and so does a failure a property finds, named for what it
  shows.
- A test that needs what CI lacks is `#[ignore = "why"]`, and one that
  needs what CI has asserts it: never one that returns early and passes.
  So tests that need a user, `HOME`, `flock` or `setsid` fail when run as
  root or without them, as CI never is.
- `cargo mutants -p <crate>` shows what no test notices. A survivor is a
  gap, or code that says more than it means: test it or simplify the code.
  One that changes nothing anyone can see is excluded in
  `.cargo/mutants.toml`, with why.
- `make check`'s tests run in seconds: keep them so.

## Docs

- A change to a flag, endpoint, default or behaviour that `README.md`
  describes updates the README in the same change.
- Diagrams are plain SVGs in `docs/images`: colours are CSS variables,
  redefined under `prefers-color-scheme: dark`, background included. No
  mermaid. A change to what a diagram shows updates it.

## Secrets

- Never print, log or commit a model key, the host's token or a token made
  from it. Check a variable with `[ -n "$VAR" ]`. Only `mensor token`
  prints one, because that is what it is asked for: keep what it prints in
  a variable, never a file. A type that holds one shows it as `..` in its
  `Debug`; the host's is a `mensor_api::Token`, which is never empty.
- The host's token comes from `MENSOR_TOKEN`, never a flag, and a Postgres
  URL, which holds its password, from `MENSOR_POSTGRES`. Tests use
  throwaway databases with made-up passwords.
- `log` is built with `max_level_off`, so nothing a dependency logs through
  it reaches a logger: tungstenite logs each handshake there, the
  `Authorization` header included. Keep it so.
- Each binary's `main` calls `mensor::start()` first, before its runtime or
  anything else, so the commands it runs cannot read its environment or
  memory.
- No credential goes into a history or a command's environment. A new
  credential variable joins `CREDENTIALS` in `crates/mensor/src/lib.rs`,
  and in `harnesses/mensor/src/deployment.rs`, which keeps it from what
  mensor-harness starts.
- `CLOUDFLARE_INCLUDE_PROCESS_ENV=true` hands a local worker every variable
  of the shell that starts it: start it with `env -i`, and never write a
  credential to `.dev.vars`.
