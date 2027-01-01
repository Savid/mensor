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
| Caller's configuration | Policy values, given to the daemon when it starts | `deny: ["com.example.bank"]` |
| Caller | Judgment: goals, choices, the outer loop | an LLM, a script, a person at a shell |

The harness names no caller, and depends on nothing that calls it.

## Rules

- **No policy of its own.** A harness never advises, ranks, vetoes or chooses. It holds no rules about what is good
  to do. Policy values, such as deny lists, come from the caller's configuration when the daemon starts
  (`--policy`). The harness enforces them mechanically. Decoding what the
  screen shows is mechanism, and belongs in the harness.
- **No answers on the caller's behalf.** A prompt is reported with what answered it. A guarded prompt is left open
  and reported; it is never answered. One kind of harness departs from this, and says so in its README: one that drives
  another agent in that agent's own program starts it so that it asks for no permission, trusts the folder it is given,
  and passes by what it asks as it starts where that grants and saves nothing.
- **Bounded actions.** Every action names its target and its bounds (steps, bytes, time), and never substitutes
  another goal.
- **Stop when a decision might change.** An action runs until it is done, its bounds run out, or the environment
  changes in a way the caller may want to decide on: a prompt, a new screen, an arrival, an exit. Changes that cannot
  matter, such as a progress counter or a moving pet, do not stop it.
- **Report what happened on the way**, not only where it ended: the prompts passed, the output that scrolled by, the
  events that did not stop it. That is the `trace`.
- **Know where each fact came from.** On screen now (`seen`), observed earlier (`remembered`), or `unknown`. `Known<T>`
  carries it.

## Command line

```
<harness> [--dir D] [--json] [--policy JSON|@FILE] COMMAND [--FIELD VALUE]... [OPERAND]...
```

| Command | Effect |
| --- | --- |
| a harness command | Send one request to the session's daemon, starting it if none answers, print the reply, and exit with its code. |
| `request JSON` | Send one request object, as `schema` describes it. `request -` reads it from standard input, for one that holds a secret: any user can read a process's arguments. |
| `schema` | Print every command's input as JSON Schema with its bounds, the policy's, what sessions share, the reply's shape and the exit codes. Starts no daemon. |
| `stop [--timeout MS]` | End the session and its daemon; see Lifecycle. Exit 0 once no daemon remains, including when none was running (`no daemon is running`); 1 when it cannot make sure. |
| `serve` | Keep a daemon in the foreground: start it, and end what it started once it has gone. The client starts this on demand; see Lifecycle. |

A command that `schema` marks `"offered": false` is for the caller itself, not for a model it works for: the caller
does not offer it, and gives it with `request -` when its input is a secret. No other command has an `offered`.

No harness command is named `request`, `schema`, `stop`, `serve`, `daemon` or `handed`.

- `--dir D` is the session directory (default `.<harness>`). It is created mode 0700, and holds `sock` (0600),
  `sock.lock`, `lock`, `daemon.json` (0600) and `log`: a harness that keeps files there names them otherwise.
- Where the system refuses a socket file but not others, `sock` is a file that holds the name of an abstract socket.
  No file mode guards that one, so the client and the daemon each check that the other is the same user. A directory
  that others can write to is refused there.
- `--json` prints the reply object. Without it, the client prints `view`, then `[reason: detail]` when there is a
  detail.
- `--policy` is the startup policy: a JSON object, or `@FILE` holding one. See Policy.
- A command line that asks for nothing the harness has exits 64 with nothing done, and says why and how it is used on
  standard error; with `--json`, it prints that refusal as a reply too.
- A command's fields are `--name value`; a list repeats its option; a flag takes no value. One field may be the
  command's operand: after the first operand, every argument is an operand, so operands may start with `-`. One of the
  command's own options there is refused, as it is more likely out of place; `--` before the operands lets it through.

## Policy

Policy values come from the caller's configuration, once, when the daemon starts.

- A harness declares its policy's fields like a command's. `schema` prints them as a top-level `"policy"`: a closed
  JSON Schema object, every field bounded and none required, since `{}` is a policy too. A harness with no policy has
  no `"policy"`.
- A daemon started on demand gets the client's `--policy`, checked against that schema, and keeps it for its life.
  Started without one, its policy is `{}`. It is never passed on as an argument, since any user can read a process's: a
  policy that holds a password comes from a `@FILE`.
- A policy may withhold a command. `schema`, under that policy, does not list it, and the daemon refuses it as one the
  harness has not.
- The client gives the same `--policy` on every call, and sends it in the request as `"policy"`. A daemon running
  with another refuses the request (64, `the daemon runs with another policy; stop it first`). Without `--policy`,
  a client takes whatever policy the daemon runs with. `stop` goes through with any policy, valid or not.

## Sessions

`schema` says what two sessions of the harness share, as a top-level `"sessions"`, judged under the `--policy` it
is given (or `{}`):

| `sessions` | Meaning |
| --- | --- |
| `independent` | Each daemon makes its own environment, such as a terminal or a browser with a fresh profile. Two sessions cannot interfere. |
| `shared` | The daemon drives something that exists once, such as a screen, a device or a persistent profile. Two sessions at once act on the same thing. |

A harness that finds that no session can run under the policy, such as one naming a program that is not there, says so
instead: `schema` then exits 64 with the reason. Only
`schema` asks it, so a harness refuses such a policy as it opens too, where it can tell.

It describes the mechanism, not a caller. A caller does not run two `shared` sessions at once unless it means to. A
harness that does not say is `shared`.

## Lifecycle

The kit creates, identifies, locks, stops, kills and cleans up daemons; a caller only runs `stop` and trusts its exit
code. A session directory belongs to one caller, and stopping it ends whatever daemon runs there. Linux and macOS 14.2
and later keep the same promises by different means.

- **Start.** A client that finds no daemon takes `lock`, checks again, and starts the keeper, `serve`, which takes
  `sock.lock` and starts the daemon. Each leads a session and process group of its own, with no controlling terminal.
  The daemon has 10 s from there to `ready`, 30 s on macOS, whose launchd starts it, the harness's `open` included; when
  it fails, the client says why. Its environment and working directory are those of the client that started it, for its
  life: a later client's reach it in no way.
- **Keeper.** However the daemon ends, by `stop`, a crash or a SIGKILL, everything it started ends with it, in whatever
  process group or session: the keeper finds it all, on Linux as its subreaper (`PR_SET_CHILD_SUBREAPER`), kills what is
  left with SIGKILL, and holds `sock.lock` until nothing is. Then it removes `sock`, the record and the folders the
  harness says end with the session (`Harness::SCRATCH`), such as a temporary profile. After a daemon that failed or was
  killed it waits 500 ms before it kills: a program that must undo something, such as a key held down, does it when its
  pipe to the daemon closes, or on Linux at a signal it asked for (`PR_SET_PDEATHSIG`). A session inside this one, which
  has a keeper of its own, is given 2 s to do the same; on macOS one inside that is given 1 s, so that the one around it
  has time left for its own. A harness whose `stop` leaves something running on purpose, such as an application opened
  for a person, says so (`Harness::LEAVES`), and then only a daemon that fails or is killed takes that with it.
- **Without its keeper.** A daemon whose keeper is killed, by any signal, ends as when its directory is removed, and
  ends what it started. If it was killed too, the next `stop` or start does. On Linux that is every process that carries
  the record's nonce in its environment, as `HARNESS_SESSION`: one that has cleared its environment is not found. That
  variable holds the nonces of every session a process is in, the outermost first and joined with `:`, so what a
  session inside this one runs ends too, and nothing of one around or beside it. The keeper and the daemon of a session
  inside another, whose environment is closed, carry the same as an argument: that daemon is killed, and its keeper has
  2 s to clean up. Where `/proc` hides them (`hidepid`, or systemd's `ProtectProc=invisible`), `stop` and a start fail,
  as it cannot be told whether one runs. On macOS a session inside this one is found as its job is.
- **What cannot be killed**, such as another user's process, is given 4 s, and is then in the record, as `left`. `stop`
  names it and exits 1 until it has gone, whatever daemon has run there since: on macOS what it has started or become
  since too, on Linux only that process. When it cannot be told what is left, `stop` says why, exits 1 and keeps the
  record. One that cannot be written, as on a full disk, is emptied, so that it cannot be read. One that Linux's `/proc`
  does not show (`hidepid`) cannot be named or told to have gone: the keeper stays until it has, and until then `stop`
  exits 1 and no other daemon starts there.
- **Identity.** Once its keeper holds `sock.lock`, the daemon writes `daemon.json`, mode 0600, whole before it has that
  name (holding the lock proves no daemon owns the one before): `{"pid", "start", "boot", "nonce", "keeper", "left"}`.
  `start` tells the process from another that takes its pid: on Linux its start time in clock ticks since boot
  (`/proc/<pid>/stat` field 22), on macOS the pid's version. `boot` is the kernel's name for this boot, in which alone
  those count (`/proc/sys/kernel/random/boot_id`, `kern.bootsessionuuid`): a record from another names nobody, and
  nothing is killed for it. `nonce` is 128 random bits, `keeper` its keeper's pid. A record that cannot be read, or is
  longer than 1 MiB, may name what still runs: `stop` and a start say so and fail until it is removed. So they do for a
  file of the kit's that is not a plain file, and for a boot that the system named only then or only now.
- **Environment.** On Linux the kit closes every process of the harness's own to its user's others as it starts
  (`PR_SET_DUMPABLE`): they cannot read its environment, where a key may be, or its memory, or trace it. That is the
  first thing the program does, so one that watches for it can still read it in the moment before, and hold its memory
  open from then on. Only the kernel closes that gap: install the binary so that its user may run it but not read it
  (owned by root, mode 0711). What a harness runs is not closed, and has the daemon's environment unless the harness
  clears it. Root still reads it all.
- **Stop.** A harness says what its `stop` ends and what it leaves, as the command's description. `stop [--timeout MS]`,
  5000 by default, at most 600000, with any policy:
  1. Asks the daemon over the socket, once it has one if it is starting, and waits until no one holds `sock.lock` and
     the recorded process is gone: then nothing it started runs either. A stopped keeper is sent SIGCONT.
  2. Past the deadline, kills the daemon with `SIGKILL`, and waits 5 s for its keeper to end the rest. It does so only
     when the record is of this boot and its pid still has its `start`, so a reused pid is never killed. When something
     is still there, `stop` says why and exits 1.
  3. Under `lock`, removes `sock`, `sock.lock` and, if nothing is left, `daemon.json` once no daemon holds the lock.
     When a lock stays taken for 5 s and no other daemon runs, whose keeper has done this, `stop` exits 1. `lock` and
     `log` stay: removing a lock file others may be waiting on would let two clients start two daemons.

  The reply is the daemon's own `stop` reply, `killed: …` or `no daemon is running`, all exit 0; exit 1 carries the
  reason in `detail`. A client waiting on the killed daemon gets an error (1).

  The daemon serves one request at a time, so a `stop` during an action waits for it, unless the action asks whether
  one waits (see Daemon), and past the deadline kills: the harness then does not end its environment itself.
- **Directory removed.** A daemon whose session directory is removed ends itself, since no `stop` can find it: it takes
  no more requests and ends the session as on `stop`, and is killed the same way when an action holds it for 5 s more.
- **On macOS** no parent keeps hold of what its children's children start, so the daemon is a launchd job, whose
  *coalition* marks everything it starts (`shared/coalition`).
  - It is for a person logged in at the Mac's screen. Without such a login no daemon starts, and the client says so.
  - The keeper and the daemon start with no more in their arguments than the session's folder and the job's, and are handed
    the client's environment, directory, umask, limits and policy over a pipe and a private socket, so `ps` shows none of
    it. The client is a program like any other there: while it runs, its user's others can read its environment.
  - The harness's program runs the daemon as its child in the job, so it is twice in `ps`. The daemon leads a process
    group of its own, in launchd's session, which has no terminal. macOS asks about files, the screen or accessibility
    for the harness's program, not for the app that the client ran in.
  - A session whose keeper was killed, or could not end everything, leaves its job in launchd until a `stop` that finds
    its record, or the next start of any harness, finds nothing left of it.
  - Not ended: work handed to another service (`open`, `launchctl`, `at`, Docker), and what forks and exits faster than
    processes can be listed.
  - Not known: what a logout does to a session. Stop it first.
- **Signals without `unsafe`.** `setsid`, `prctl`, `wait` and `kill` come from `rustix` (see Engineering), not from a
  `kill` binary, whose options differ between toybox, busybox and util-linux.

## Daemon

One daemon per session directory. It owns the environment and all memory, and serves one request line and one reply
line per connection, in order. The request loop has no timers. An action may take 600 s at most. A shared resource
lease may have a one-shot expiry to release the resource when its holder goes idle. A harness may also serve a
read-only side socket its policy names, on threads of its own, so that its environment can be watched while a request
runs. A side socket never changes the environment or the daemon's memory, takes no policy or command, and serves
nothing a command could not read; it sends the daemon's secrets only to the environment the daemon started. It is mode
0600 and ends with the daemon. Only errors go to the log. A panic in a command becomes an `error` reply; the daemon
serves on. The client starts it detached, in its own session and process group (see Lifecycle), and waits for its
`ready` line; when that does not come, it exits 1 with what the daemon logged.

### A caller that has gone

A caller has gone once it has closed its connection; one that only writes no more has not. A request whose caller has
gone before its turn, or that a `stop` overtakes, is not begun. One under way is not stopped: only the harness knows
what may be cut short. `caller::wait` sleeps until its caller has gone or a `stop` waits, and `caller::fd` is a
descriptor to poll beside others for the same. A client goes too, and exits 6, once nobody can read its standard output
any more: one whose own caller was killed does not keep the session waiting. One that is only read late stays, and so
does a `stop`.

- An action that only waits ends then. One that changes something ends where it leaves no half of it.
- A reply nobody takes is lost, as the kit keeps none. So an action that hands something out once, such as an answer
  that the next request will not repeat, asks `caller::gone` last, and if its caller has gone keeps it for the next. A
  caller that a `stop` overtakes is still there, and gets it. It hands out no more than a reply holds.

## Request

One JSON object on one line: `{"cmd": NAME, ...input}`, with `"policy"` when the client was given one; no field is
named `cmd` or `policy`. The kit checks it against the command's specification
before the harness sees it. Unknown fields, missing required fields, wrong types and values out of bounds are refused
with nothing done. The specification is the schema: what `schema` prints and what the check enforces come from one
value, so they cannot drift.

An integer may be written `2000.0`, as JSON Schema allows. Every input is bounded: integers by minimum and maximum,
strings by length, lists by length and each item's length. A string's length counts characters (Unicode scalar
values), as JSON Schema's `minLength` and `maxLength` do, not bytes; the whole request line is bounded in bytes, at 64
KiB.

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
An exit of 6 does not say that the action was done: a client that nobody reads any more does not wait for its reply, and
the action may then not have begun, as in `say hello | :`. Standard error says which it was.

- A caller may pass on only the `detail` of an `error` or a `refused`, so it says all there is to say.
- `trace` holds at most 200 events of at most 400 bytes of text each. Past them the oldest go, and a first `dropped`
  event counts those.
- `media` holds at most 4 images, each `image/png`, `image/jpeg` or `image/webp` and at most 4 MiB of standard
  base64. Of more, the last 4 are kept; `detail` says how many were left out, and why.
- The reply line, newline included, is at most 17 MiB: the media at their bound and 1 MiB for the rest. The
  client reads no further, and exits 1 with an error that says the reply was too long.
- `facts` is an object. A fact whose source matters is a `Known`: `{"source": "seen", "value": …, "at": …}`,
  `remembered` likewise, or `{"source": "unknown"}`. `at` is the harness's own clock: a turn, or milliseconds since the
  session began.

## Engineering

- Rust 2024, the toolchain pinned in `rust-toolchain.toml`, and the workspace's lints, pedantic clippy included.
  `#![forbid(unsafe_code)]`, but for tty-harness's one reviewed exception. No `unwrap` or `expect`
  outside tests.
- Dependencies: std, serde and serde_json, and in the kit `rustix`, without `unsafe`: `process` and `thread`, for the
  keeper and `stop`, `event`, to tell that a caller has gone, `fs`, for the inotify that tells a daemon its directory is
  gone, and `net`, to tell whose process is at the other end of a socket. On macOS also `nix`, for kqueue, and
  `shared/coalition`. A harness that needs another crate lists it in its README with the reason (`tty-harness`:
  `rustix`, for the pseudo-terminal, and `libc`, for its one `unsafe`: a program's session and signals, before it
  execs).
- No async runtime or periodic idle wakeups. Wait on file descriptors with a deadline.
  Within a request, a backend without change notifications may make bounded probes until the requested
  condition is met or its deadline expires. Measure time on the monotonic clock.
- Fixed buffers, reused across requests. No cache grows without bound. A side socket's readers are capped in number,
  each with one fixed buffer, its request read within one deadline and every later read and write within its own.
- Hard cutover: one current CLI and request shape, no compatibility shims or aliases. Cut what has no user.
- Small, flat modules. Comments say what code does or why a constraint exists.

## Tests

- Goldens record **observations**, never preferred actions: a screen in, a view out. Rewrite them with
  `GOLDENS_WRITE=1 cargo test -p <harness>` and review the diff.
- Fakes stand in for the environment where a real one is slow or unavailable; real ones run where they are cheap.
- `harness-kit-conformance <binary>` checks any harness against this contract: the schema bounds every input and the
  policy, which requires no field, `sessions` is `independent` or `shared`, out-of-bounds requests are refused, the
  reply's shape and codes, that `request -` is answered as `request JSON` is, that `offered` is only ever `false`, that
  `stop` exits 0, leaves no socket, lock or record and is idempotent, and that a request with another policy is refused.
- The kit's own tests wedge a daemon (the echo example's `hang`, offered only with `ECHO_HARNESS_HANG` set) and check
  that `stop` ends it within its timeout with everything it started, as a SIGKILL of the daemon does, and never kills a
  pid whose `start` is not the record's.
