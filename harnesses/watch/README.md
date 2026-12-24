# watch-harness

Several commands at once behind the [harness contract](../kit/HARNESS.md): services, log followers, builds and probes.
What they print goes into one timeline, between calls too. One `wait` stops at the first line that matters in any of
them, when one of them ends or begins to fail, or once all has been well for a while.

```sh
watch-harness add --name db ./db.sh
watch-harness add --name api sh -c 'cd app && exec python3 -u api.py'
watch-harness add --name health --every_ms 1000 curl -fsS localhost:8080/health
watch-harness wait --match api=listening                           # [done: api matched "listening" at 1.32s]
watch-harness wait --match '*=(?i)error|panic' --steady_ms 30000   # healthy for 30 s, or what went wrong
watch-harness wait --match '*=(?i)error|panic' --new --steady_ms 30000   # or anything these have not printed before
watch-harness wait --timeout_ms 0                                  # what happened since the last wait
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
| `wait` | `match` and `ignore` (`NAME=REGEX`, up to 16 each), `new`, `steady_ms`, `timeout_ms` (60000, and `steady_ms` more), `from_now`; no time is over 590000 | done at a match, or with `steady_ms` once all has been well for that long; changed when a source ends, when a probe begins to fail or to succeed, at a new kind of line, and at a match with `steady_ms`; ended when no source it looks at runs any more; bound at `timeout_ms` |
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
  wait. The reply says that it restarted, since what happened between two runs is not in the timeline. A follower that
  begins again at its start gives its lines twice: use its option to begin at the end, such as `--tail 0`.
- With `every_ms` it is a probe, started again that long after its last start, or once it has ended if that is later.
  Only what differs from the run before is kept: a new line, and `-- no longer: …` for one that is gone. It fails when it
  exits with another status than 0, or runs for more than 10 s and than `every_ms`, when it is ended. A run's first 1000
  lines and 256 KiB are compared, and a reply says when there were more.

Adding a name again ends the command that runs under it and starts the new one in its place. The old lines can still
be read, but no wait goes back to them, and the kinds of line it has printed are still known.

Give each log a source of its own, so that its lines carry its name. Many programs hold their output back when they write
to a pipe: a source that is silent for no reason may need `python3 -u`, `stdbuf -oL` or its own flag for it. A follower
is only as good as its command: `kubectl logs -f -l app=web` never looks at the pods that come later.

A source is ended with a SIGTERM to its process group, and a SIGKILL 2 s later to every process left in its session.
What a command leaves running when it exits by itself is ended the same way. Only a process that made a session of its
own (`setsid`, a daemon) outlives its source.

## Waiting

Every line has a number, and the seconds since the session began. A `wait` looks first at the lines no wait has passed
yet, in order, so what was printed between two calls is not missed, and stops at the first that matches. It passes only
the lines of the sources its patterns name, or of all for `*`, with `new`, or with no pattern. The rest stay unread:
`api=ready` and then `db=ready` works in whichever order they came.

That a source ended, or that a probe turned from one to the other, stops one wait, whichever sources it looks at; or it is
told in the reply of a wait that stopped at something else. A probe that turned several times is told once, as it is now.

`steady_ms` succeeds only when all has been well for that long, among the sources the wait looks at: no match, no end,
nothing new with `new`, every probe succeeding, no source restarting, and every line looked at. The time begins once
every probe succeeds, so `--steady_ms 1` waits until they do. A source that has failed and is not run again ends the
wait at once: drop it, add it again, or ignore it. A source that ended with status 0 is no trouble. One that is silent may be
idle or stuck, which a wait cannot tell: the reply names those that printed nothing for half of the time or more.

A pattern is a regular expression in [regex-lite](https://docs.rs/regex-lite)'s syntax: `(?i)` ignores case, and there
is no look-around, for which `ignore` stands in. It is matched against each line as printed, without its colours, and
against how a run ended: `build=exited 0`, `api=was killed`. What `ignore` matches, a line or an end, stops nothing.

`new` stops at a line of a kind its source has not printed before, for trouble that cannot be named beforehand. It looks
at every source, whatever `match` names. Lines of one source that differ only in numbers, ids, dates and addresses are of
one kind. A number from 100 to 599, 000 or 0 that stands alone may be a status, so a 500 is not of a kind with a 200,
unless that place in the line has held other numbers too, as a duration's has. `new` has limits:

- Trouble that a source has printed before is not new when it comes back. Match what you know.
- A number that grows is not seen: `errors: 3` is of a kind with `errors: 7`. Match `errors: [1-9]`.
- A log whose words vary with every line, such as names, prints a new kind each time. Past 1000 kinds a source's lines are
  not told apart any more, the reply says so, and no stretch with `new` is steady.
- It needs the usual lines first: let the source print some, as `tail -n 1000 -F` does.

`from_now` passes over the unread lines, and says how many there were, how many matched and which kinds are among them,
which are known from then on. Use it before the change you wait for: after it, what it did may be among them.

What comes within 400 ms after a match is told with it, until its source is quiet for 100 ms, so a stack trace comes with
its first line. It is not passed: another pattern still finds it, and the same one finds what was not shown.

## What a reply tells

```
$ watch-harness wait --new --match '*="status": 5' --steady_ms 45000
  2614 lines of 6 known kinds
> #3607 22.48s web-1: {"ts": "16:40:23.567", "level": "info", "msg": "price feed behind, answering from cache", …}
sources at 22.58s, 16:40:23 UTC:
  web-1: running, 794 new, last 0.01 s ago
  web-2: running, 816 new, last 0.02 s ago
  client: running, 1238 new, last 0.01 s ago
  health: succeeds for 22.30 s, last 0.41 s ago: {"ok":true,"queue":3}
[changed: web-1 printed a new kind of line at 22.48s]
```

A kind of line is told once, with its newest line and, for several, their count and range, and from then on only counted:
what is new stands out. Of more than 16 new kinds each source's rarest are told, and the reply says how many more there
are and where, to `read`. Those are still new to a later wait, but for one of 10 lines or more, which is a usual one.

The detail begins with what stopped the wait. Then it says what else became of a source, and what the wait did not see:
lines a source printed faster than they were read, and the time it restarted. "Nothing matched" is only said once every line
printed until then was looked at. If that takes more than 3 s past its time, the wait stops and says so. A wait that found
nothing says where the last match was, if an earlier wait passed it.

Lines are in the order they were read. Of two sources that print at the same moment, either may be first, by some 10 ms.

Each source keeps its newest 4 MiB of lines, so one that floods pushes out only its own. A line of more than 8 KiB is
taken in pieces, and one that does not end, as a prompt does not, is taken once its source is quiet for 0.5 s. Blank lines,
escape sequences and control characters are left out, and a carriage return ends a line.

`facts` holds, for a `wait`, `now`, the `line`, `source` and `pattern` it stopped at, the `exit` status if that was how a
run ended (128 and the signal for one that was killed), and how many lines are `unread`;
for a `read`, how many were `matching` and `shown`, and the `next`; for `sources`, each one's `name`, `running`, `runs`
and `exit`. `trace` is empty: what happened on the way is the view.

## Policy

| Field | |
|---|---|
| `allow` | The only commands that may be sources, each as its words: `tail -F /var/log/app.log`. A last word `*` allows any further arguments: `kubectl logs *`. Any command, if not given. |

An allowed command runs as the harness's user with its environment, and `*` lets through every option the command has:
allow only what can do no more than you mean. `sh *` allows everything.

## Sessions

`schema` reports `"sessions": "independent"`: each daemon runs commands of its own. A session serves one call at a time:
to look at the logs during a long wait, use a second session.

Three limits are harness-kit's:

- A `wait` holds its session until it ends, even when its caller has given up on it. What it passed is then in no reply,
  though `read` still shows it, and a later wait that finds nothing says where the last match was.
- `stop` cannot interrupt a `wait`: it kills the daemon after its timeout. The sources end with their daemon however it
  ends, but when it is killed, what they started in turn may be left running.
- An argument of `add` holds no newline or tab. Put a script of several lines in a file.

## Build and verify

```sh
make build-harnesses                         # target/harness/watch-harness, built with --profile harness
cargo test -p watch-harness                  # over real sh commands, and the conformance check
```

It needs Linux 5.3 or later, and `setpriv` and `setsid` (util-linux). Besides the kit's dependencies it
uses `regex-lite` for the patterns, which looks at some 300,000 lines a second, where `regex` is faster and would more
than double the binary; and `rustix`, to wait on a command's output and exit at once and to signal its process group
without `unsafe`.
