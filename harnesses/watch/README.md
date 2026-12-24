# watch-harness

Several commands at once behind the [harness contract](../kit/HARNESS.md): services, log followers, builds and probes.
What they print goes into one timeline, between calls too. One `wait` stops at the first line that matters in any of
them, when one of them ends, or once neither has happened for a while.

```sh
watch-harness add --name db ./db.sh
watch-harness add --name api sh -c 'cd app && exec python3 -u api.py'
watch-harness add --name health --every_ms 1000 curl -fsS localhost:8080/health
watch-harness wait --match api=listening                           # [done: api matched "listening" at 1.32s]
watch-harness wait --match '*=(?i)error|panic' --steady_ms 30000   # healthy for 30 s, or what went wrong
watch-harness wait --new --from_now --steady_ms 30000              # or anything these have not printed before
watch-harness read --source api --match req-81f3                   # look back
watch-harness add --name api sh -c 'cd app && exec python3 -u api.py'   # start it again after a fix
watch-harness stop                                                 # ends every source
```

A shell does as well for one command, or when what to look for and what to do about it are both known beforehand: a loop
over `grep` can then act in the same call. This is for several sources at once, for what happens between two calls, and
for trouble that is recognised only when it is seen.

A mind uses it through a hand that runs it, and spends nothing while a `wait` is in the
[background](../../README.md#the-minds-own-tools):

```sh
mensor hand --mind main --hand watch --dir app --capabilities '' \
  --harness watch=/usr/local/bin/watch-harness --harness-env watch=KUBECONFIG \
  --harness-policy watch='{"allow": ["kubectl get *", "kubectl logs *"]}'
```

## Commands

| Command | Input | Stops with |
|---|---|---|
| `add` | `name`, `argv` (operand), `restart`, `every_ms` (100–600000) | done, at once: the command runs; error when it could not be started |
| `wait` | `match` and `ignore` (`NAME=REGEX`, up to 16 each), `new`, `steady_ms`, `timeout_ms` (60000, or `steady_ms`), `from_now` | done at a match, or with `steady_ms` once that long has passed with nothing to stop at; changed when a source ends, at a new kind of line, or at a match with `steady_ms`; ended when no source it is for runs any more; bound at `timeout_ms` |
| `read` | `source`, `match`, `ignore`, `from`, `limit` (40, at most 500) | done: the newest lines, or the first from a number on |
| `sources` | | done: each source's command and state |
| `drop` | `names` (operand) | done: they are ended and their lines forgotten |
| `stop` | | done: every source is ended |

Exit codes: 0 done, 2 changed or bound, 3 ended, 64 refused, 1 error.

## Sources

A source is a command that runs without a shell, a terminal or input, in the directory and environment of the session's
first command. Its output and errors are read as one stream. There are at most 16.

- By default it runs once, and its end stops a wait, whatever its exit status.
- With `restart` it starts again 1 s after it exits, as a log follower that loses its connection needs. Its exits stop no
  wait. The reply says that it restarted, since what happened between two runs is not in the timeline.
- With `every_ms` it is a probe, started again that long after its last start, or once it has ended if that is later.
  Only what differs from the run before is kept: a new line, `-- no longer: …` for one that is gone, and another exit
  status. A wait stops when the status goes from 0 to another or back.

Adding a name again ends the command that runs under it and starts the new one in its place. The old lines can still
be read, but no wait goes back to them.

Give each log a source of its own, so that its lines carry its name. Many programs hold their output back when they write
to a pipe: a source that is silent for no reason may need `python3 -u`, `stdbuf -oL` or its own flag for it.

A source is ended with a SIGTERM to its process group, and a SIGKILL 2 s later to every process left in its session.
What a command leaves running when it exits by itself is asked to end too, and killed 1 s later. Only a process that made
a session of its own (`setsid`, a daemon) outlives its source.

## Waiting

Every line has a number, and the seconds since the session began. A `wait` looks first at the lines no wait has passed
yet, in order, so what was printed between two calls is not missed, and stops at the first that matches. It passes only
the lines of the sources its patterns name, or of all for `*` or with no pattern. The rest stay unread: `api=ready` and
then `db=ready` works in whichever order they came. The end of any source stops it, once.

A pattern is a regular expression in [regex-lite](https://docs.rs/regex-lite)'s syntax: `(?i)` ignores case, and there
is no look-around, for which `ignore` stands in. It is matched against each line as printed, without its colours. The
harness's own notes, such as `-- exited 1`, match in a `read` only.

`new` stops at a line of a kind its source has not printed before, for trouble that cannot be named beforehand. Lines of
one source that differ only in numbers, ids, dates and addresses are of one kind. A number from 100 to 599 that stands
alone may be a status, so a 500 is not of a kind with a 200, unless that place in the line has held other numbers too, as
a duration's has. Let a source print its usual lines first, as `tail -n 1000 -F` does.

`from_now` passes over the unread lines, whose kinds are then known, and says how many there were and how many matched.
What follows a match is waited for until its source is quiet for 100 ms, 400 ms at most, so a stack trace comes with its
first line. It is told but not passed: another pattern still finds it.

## What a reply tells

```
$ watch-harness wait --new --from_now --match '*="status": 5' --steady_ms 45000
  993 unread lines passed over, 0 of them matching
  2613 lines of 4 known kinds
> #3607 22.48s web-1: {"ts": "16:40:23.567", "level": "info", "msg": "price feed behind, answering from cache", …}
  61 lines of 5 known kinds
sources at 22.88s:
  web-1: running, 794 new, last 0.01 s ago
  web-2: running, 816 new, last 0.02 s ago
  web-3: running, 820 new, last 0.01 s ago
  client: running, 1238 new, last 0.01 s ago
[changed: web-1 printed a new kind of line at 22.48s]
```

A kind of line is told once, with its count and its newest line, and from then on only counted: what is new stands out.
Of more than 12 new kinds the rarest are told, and the reply says how many are not.

The detail says what the wait did not see: lines a source printed faster than they were read, the time it restarted, a
source that had already ended, and, after a steady stretch, one that printed nothing in it. "Nothing matched" is only
said once every line printed until then was looked at. A wait that found nothing says where the last match was, if an
earlier wait passed it.

Each source keeps its newest 4 MiB of lines, so one that floods pushes out only its own. A line is kept to 8 KiB and says
how much more it had. Blank lines, escape sequences and control characters are left out, and a carriage return ends a
line.

`facts` holds, for a `wait`, `now`, the `line`, `source` and `pattern` it stopped at, and how many lines are `unread`;
for a `read`, how many were `matching` and `shown`, and the `next`; for `sources`, each one's `name`, `running`, `runs`
and `exit`. `trace` is empty: what happened on the way is the view.

## Policy

| Field | |
|---|---|
| `allow` | The only commands that may be sources, each as its words: `tail -F /var/log/app.log`. A last word `*` allows any further arguments: `kubectl logs *`. Any command, if not given. |

An allowed command runs as the harness's user with its environment, and `*` lets through every option the command has:
allow only what can do no more than you mean. `sh *` allows everything.

## Sessions

`schema` reports `"sessions": "independent"`: each daemon runs commands of its own. A session serves one call at a time,
so a `wait` holds it until it ends, even when its caller has given up on it. What that wait passed is then in no reply,
though `read` still shows it.

## Build and verify

```sh
make build-harnesses                         # target/harness/watch-harness, built with --profile harness
cargo test -p watch-harness                  # over real sh commands, and the conformance check
```

It needs Linux 5.3 or later and `setsid` (util-linux; busybox and toybox have it too). Besides the kit's dependencies it
uses `regex-lite` for the patterns, which looks at some 300,000 lines a second, where `regex` is faster and would more
than double the binary; and `rustix`, to wait on a command's output and exit at once and to signal its process group
without `unsafe`.
