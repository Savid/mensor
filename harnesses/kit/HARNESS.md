# The harness contract

A harness is an observation and execution adapter for one environment: a terminal program, a game, a phone screen,
a browser, a robot. A caller, human or program, drives the environment through it. The harness **decodes** what the
environment shows, **remembers** what it observed, **routes** over what it knows, **executes** bounded actions and
**reports** what happened. It never decides what to do.

`harness-kit` implements the parts every harness shares. A harness built on it supplies only its environment.

## Tiers

| Tier | Holds | Example |
| --- | --- | --- |
| Harness | Mechanism: decoding, memory, inner loops, bounds | `tty-harness run` waits for the command's exit code |
| Caller's configuration | Policy values, given to the daemon when it starts | `guard: ["password", "[Y/n]"]`, a deny list |
| Caller | Judgment: goals, choices, the outer loop | an LLM, a script, a person at a shell |

The harness names no caller, and depends on nothing that calls it.

## Rules

- **No policy of its own.** A harness never advises, ranks, vetoes or chooses. It holds no rules about what is good
  to do. Policy values, such as guards and deny lists, come from the caller's configuration when the daemon starts
  (`--policy`), and a request can only tighten them. The harness enforces them mechanically. Decoding what the
  screen shows is mechanism, and belongs in the harness.
- **No answers on the caller's behalf.** A prompt is reported with what answered it. A guarded prompt is left open
  and reported; it is never answered.
- **Bounded actions.** Every action names its target and its bounds (steps, bytes, time), and never substitutes
  another goal.
- **Stop when a decision might change.** An action runs until it is done, its bounds run out, or the environment
  changes in a way the caller may want to decide on: a prompt, a new screen, an arrival, an exit. Changes that cannot
  matter, such as a progress counter or a moving pet, do not stop it.
- **Report what happened on the way**, not only where it ended: the prompts passed, the output that scrolled by, the
  events that did not stop it. That is the `trace`.
- **Know where each fact came from.** On screen now (`seen`), observed earlier (`remembered`), said by the caller
  (`told`), or `unknown`. `Known<T>` carries it.

## Command line

```
<harness> [--dir D] [--json] [--policy JSON|@FILE] COMMAND [--FIELD VALUE]... [OPERAND]...
```

| Command | Effect |
| --- | --- |
| a harness command | Send one request to the session's daemon, starting it if none answers, print the reply, and exit with its code. |
| `request JSON` | Send one request object, as `schema` describes it. |
| `schema` | Print every command's input as JSON Schema with its bounds, the policy's, what sessions share, the reply's shape and the exit codes. Starts no daemon. |
| `stop [--timeout MS]` | End the session and its daemon; see Lifecycle. Exit 0 once no daemon remains, including when none was running (`no daemon is running`); 1 when it cannot make sure. |
| `serve` | Run the daemon in the foreground. The client starts it on demand. |

- `--dir D` is the session directory (default `.<harness>`). It is created mode 0700, and holds `sock` (0600),
  `sock.lock`, `lock`, `daemon.json` (0600) and `log`.
- `--json` prints the reply object. Without it, the client prints `view`, then `[reason: detail]` when there is a
  detail.
- `--policy` is the startup policy: a JSON object, or `@FILE` holding one. See Policy.
- A command's fields are `--name value`; a list repeats its option; a flag takes no value. One field may be the
  command's operand: after the first operand, every argument is an operand, so operands may start with `-`.

## Policy

Policy values come from the caller's configuration, once, when the daemon starts; requests can only tighten them.

- A harness declares its policy's fields like a command's. `schema` prints them as a top-level `"policy"`: a closed
  JSON Schema object, every field bounded. A harness with no policy has no `"policy"`.
- A daemon started on demand gets the client's `--policy`, checked against that schema, and keeps it for its life.
  Started without one, its policy is `{}`.
- The client gives the same `--policy` on every call, and sends it in the request as `"policy"`. A daemon running
  with another refuses the request (64, `the daemon runs with another policy; stop it first`). Without `--policy`,
  a client takes whatever policy the daemon runs with. `stop` goes through with any policy.
- A command may carry a field of a policy field's name only if the policy field says how a request narrows it, in
  its schema's `"narrow"`:

  | `narrow` | Type | The request's value |
  | --- | --- | --- |
  | `within` | list | Every item must be among the policy's; it replaces the policy's list. |
  | `adds` | list | Its items are added to the policy's. |
  | `atMost` | integer | May not exceed the policy's. |
  | `atLeast` | integer | May not be below the policy's. |

  The kit merges each such field before the harness sees the request, so the harness reads what applies: the
  policy's value when the request has none. A request that would loosen the policy is refused (64) with nothing
  done.

## Sessions

`schema` says what two sessions of the harness share, as a top-level `"sessions"`, judged under the `--policy` it
is given (or `{}`):

| `sessions` | Meaning |
| --- | --- |
| `independent` | Each daemon makes its own environment, such as a terminal or a browser with a fresh profile. Two sessions cannot interfere. |
| `shared` | The daemon drives something that exists once, such as a screen, a device or a persistent profile. Two sessions at once act on the same thing. |

It describes the mechanism, not a caller. A caller does not run two `shared` sessions at once unless it means to. A
harness that does not say is `shared`.

## Lifecycle

The kit creates, identifies, locks, stops, kills and cleans up daemons; a caller only runs `stop` and trusts its exit
code. A session directory belongs to one caller, and stopping it ends whatever daemon runs there.

- **Start.** A client that finds no daemon takes `lock`, checks again, and starts `<harness> --dir <real path> [--policy
  P] serve`. The daemon calls `setsid`, so it leads its own session and process group with no controlling terminal,
  and everything it starts is in that group unless it moves itself out.
- **Identity.** Once it holds `sock.lock`, the daemon writes `daemon.json`, mode 0600, created exclusively (a stale one
  is removed first; holding the lock proves no daemon owns it): `{"pid", "start", "exe", "nonce"}`. `start` is the
  process's start time in clock ticks since boot (`/proc/<pid>/stat` field 22), `exe` the binary it runs, `nonce`
  128 random bits it keeps in memory. On exit it removes the record only if the nonce is still its own.
- **Stop.** `stop [--timeout MS]`, 5000 by default, at most 600000, with any policy:
  1. Asks the daemon over the socket, and waits until no one holds `sock.lock` and the recorded process is gone.
  2. Past the deadline, kills the daemon's process group (or the daemon alone, if it leads none) with `SIGKILL`, but
     only when the record names a live process that is this session's daemon: the same pid **and** start time,
     `/proc/<pid>/exe` the record's binary (or that path ` (deleted)`, after an upgrade), `serve` its last argument,
     and this session's `sock.lock`, a plain file, among its open files. Anyone who can write the session directory
     can write the record, so a record that fails any check is never acted on: `stop` says why and exits 1.
  3. Under `lock`, removes `sock`, `sock.lock` and `daemon.json` once no daemon holds the lock. `lock` and `log`
     stay: removing a lock file others may be waiting on would let two clients start two daemons.

  The reply is the daemon's own `stop` reply, `killed: …` or `no daemon is running`, all exit 0; exit 1 carries the
  reason in `detail`. A client waiting on the killed daemon gets an error (1).
- **Signals without `unsafe`.** `setsid`, `getpgid` and `kill` come from `rustix` (see Engineering), not from a `kill`
  binary, whose options differ between toybox, busybox and util-linux.

## Daemon

One daemon per session directory. It owns the environment and all memory, blocks in `accept`, and serves one request
line and one reply line per connection, in order. It has no timers and writes only its log, on errors. A panic in a
command becomes an `error` reply; the daemon serves on. The client starts it detached, in its own session and process group (see Lifecycle), and
waits for its `ready` line.

## Request

One JSON object on one line: `{"cmd": NAME, ...input}`, with `"policy"` when the client was given one; no field is
named `cmd` or `policy`. The kit checks it against the command's specification
before the harness sees it. Unknown fields, missing required fields, wrong types and values out of bounds are refused
with nothing done. The specification is the schema: what `schema` prints and what the check enforces come from one
value, so they cannot drift.

Every input is bounded: integers by minimum and maximum, strings by length, lists by length and each item's length.
A string's length counts characters (Unicode scalar values), as JSON Schema's `minLength` and `maxLength` do, not
bytes; the whole request line is bounded in bytes, at 64 KiB.

## Reply

```json
{"code": 2,
 "view": "text the caller reads",
 "facts": {"...": "what the harness knows, as typed values"},
 "stopped": {"reason": "guard", "detail": "a prompt contains \"[Y/n]\"; 2 keys not sent"},
 "trace": [{"ms": 41, "event": "prompt", "text": "Do you want to continue? [Y/n]"}],
 "media": [{"mediaType": "image/png", "width": 743, "height": 1568, "data": "<base64>"}]}
```

| `stopped.reason` | Code | Means |
| --- | --- | --- |
| `done` | 0 | The action reached its target. |
| `changed` | 2 | The environment changed in a way that may change the caller's decision. |
| `guard` | 2 | It stopped before something a guard names. Nothing answered it. |
| `bound` | 2 | A bound ran out: steps, bytes or time. |
| `ended` | 3 | The environment ended: the program exited, the game is over. |
| `error` | 1 | The harness or the environment failed. `detail` says how. |
| `refused` | 64 | Nothing was done: the request was malformed or out of bounds, or the command cannot run now. |

The client exits 6 when it cannot print a reply, and 1 when it cannot reach a daemon. The code is always the reason's.

- `trace` holds at most 200 events of at most 400 bytes of text each. A last `dropped` event counts what did not
  fit.
- `media` holds at most 4 images, each `image/png`, `image/jpeg` or `image/webp` and at most 4 MiB of standard
  base64.
- The reply line, newline included, is at most 32 MiB: the media at their bound and as much again for the rest. The
  client reads no further, and exits 1 with an error that says the reply was too long.
- `facts` is an object. A fact whose source matters is a `Known`: `{"source": "seen", "value": …, "at": …}`,
  `remembered` and `told` likewise, or `{"source": "unknown"}`. `at` is the harness's own clock: a turn, or
  milliseconds since the session began.

## Engineering

- Rust 2024, the toolchain pinned in `rust-toolchain.toml`, and the workspace's lints, pedantic clippy included.
  `#![forbid(unsafe_code)]`, but for tty-harness's one reviewed exception. No `unwrap` or `expect`
  outside tests.
- Dependencies: std, serde and serde_json, and in the kit `rustix` (`process` only), for `setsid`, `getpgid` and
  `kill` without `unsafe`. A harness that needs another crate lists it in its README with the reason
  (`tty-harness`: `rustix`, for the pseudo-terminal, and `libc`, for its one `unsafe`: resetting the signals a
  program inherits).
- No async runtime. No polling and no idle wakeups: block in `accept`, and wait on file descriptors with a deadline.
  Time is measured on the monotonic clock.
- Fixed buffers, reused across requests. No cache grows without bound.
- Hard cutover: one current CLI and request shape, no compatibility shims or aliases. Cut what has no user.
- Small, flat modules. Comments say what code does or why a constraint exists.

## Tests

- Goldens record **observations**, never preferred actions: a screen in, a view out. Rewrite them with
  `GOLDENS_WRITE=1 cargo test -p <harness>` and review the diff.
- Fakes stand in for the environment where a real one is slow or unavailable; real ones run where they are cheap.
- `harness-kit-conformance <binary>` checks any harness against this contract: the schema bounds every input and
  the policy, `sessions` is `independent` or `shared`, out-of-bounds requests are refused, the reply's shape and
  codes, the session's permissions (the record's included), that `stop` exits 0, leaves no socket, lock or record
  and is idempotent, that a request with another policy is refused, and that no request can loosen the policy.
- The kit's own tests wedge a daemon (the echo example's `hang`, offered only with `ECHO_HARNESS_HANG` set) and
  check that `stop` kills it within its timeout, and that a forged record (another start time, or another live
  process described exactly) is never acted on.
