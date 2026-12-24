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
watch-harness wait --ignore '*=exited 0'                           # until every source has ended, or one fails
watch-harness wait --timeout_ms 0                                  # what happened since the last wait
watch-harness read --source api --match req-81f3                   # look back
watch-harness add --name api sh -c 'cd app && exec python3 -u api.py'   # start it again after a fix
watch-harness wait --steady_ms 1 --from_now --ignore health=exited # until its probe succeeds again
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
  --harness-policy watch='{"allow": ["kubectl logs -f deploy/web", "kubectl get pods"]}'
```

A hand that ends stops its sources. One that is killed cannot: they run on, probes included, under the policy and the
environment they had, until its session is stopped with `watch-harness --dir <clones>/.state/<ID>/watch stop`. The hand
that comes next stops them only if it has used the session. A systemd service with its default `KillMode` ends them with
the hand. Look into a session by hand only while its daemon runs: any other command than `stop` starts one, with the
environment, directory and policy of your shell, and the mind's next command goes to it.

In a container, run the hand under an init that reaps, such as `docker run --init`'s. What a source leaves behind when
it is killed, as `sleep` in `sleep 60 | cat`, is otherwise a zombie until the container ends, and a probe can fill the
process table with them.

## Commands

| Command | Input | Stops with |
|---|---|---|
| `add` | `name`, `argv` (operand), `restart`, `every_ms` (100–600000) | done, at once: the command runs; error, with nothing ended or started, when there is no such program |
| `wait` | `match` and `ignore` (`NAME=REGEX`, up to 16 each), `new`, `steady_ms`, `timeout_ms` (60000, and `steady_ms` more), `from_now`; no time is over 590000 | done at a match, or with `steady_ms` once all has been well for that long; changed when a source ends, when a probe begins to fail or to succeed, at a new kind of line, and at a match with `steady_ms`; ended when no source it looks at runs any more; bound at `timeout_ms` |
| `read` | `source` (one or more), `match`, `ignore`, `from`, `limit` (40, at most 500) | done: the newest lines, or the first from a number on, up to 16 KiB |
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
  Only what differs from the run before is kept: a new line, and `no longer: …` for one that is gone, unless one line
  took the place of another. How its first run ends stops no wait: a service may be starting. After that it fails when it
  exits with another status than 0, cannot be started, or runs for more than 10 s and than `every_ms`, when it is
  ended. A run's first 1000 lines and 256 KiB are compared, and a reply says when there were more. What it prints is told
  once it has ended. A run costs a look at every process of the machine, for what it left running: some 10 µs of CPU for
  each, so 3% of a core for a run a second among 3000 processes.

Adding a name again ends the command that runs under it and starts the new one in its place. The old lines can still
be read, but no wait goes back to them, and the kinds of line that waits have passed are still known.

Give each log a source of its own, so that its lines carry its name. Many programs hold their output back when they
write to a pipe: a source that is silent for no reason may need `python3 -u`, `stdbuf -oL` or its own flag for it. A
follower is only as good as its command: `kubectl logs -f -l app=web` never looks at the pods that come later.

A source is ended with a SIGTERM to its process group, and a SIGKILL 2 s later to every process left in its session.
What a command leaves running when it exits by itself is ended the same way; the source has ended when its command has.
The reply of `add`, `drop` and `stop` says which sources had to be killed, and what became of one that no wait has told.

Some processes outlive their source. One that made a session of its own (`setsid`, a daemon) does, and so does a
container: `docker run` only asks for it, and leaves it running when it is killed itself. What runs as another user, as
through `sudo`, cannot be killed, which the reply says, and does not end with a daemon that is killed.

## Waiting

Every line has a number, and the seconds since the session began. A `wait` looks first at the lines no wait has passed
yet, in order, so what was printed between two calls is not missed, and stops at the first that matches. It passes only
the lines of the sources its patterns name, or of all with `new` or with no pattern. A name that ends in `*` stands for
every source that begins so: `web-*=ready`, and `*=ready` for any. The rest stay unread: `api=ready` and then `db=ready`
works in whichever order they came.

That a source failed, or that a probe began to, stops one wait, whichever sources it looks at. That one ended well, or a
probe came to succeed, stops only a wait that looks at it. Either way it is told once: a wait that stops at something
else tells it too. A probe that turned several times is told once, as it is now.

A pattern that names a probe looks at what the probe says now: the lines and the status of the next run, changed or not.
`queue=^0$` stops though the queue was empty before, and `health=exited 0` waits for a run that succeeds. A run counts
if it began after the wait did. `*=^0$` names none, and looks at the lines of a probe as at any other's.

`steady_ms` succeeds only when all has been well for that long, among the sources the wait looks at: no match, no end,
nothing new with `new`, every probe succeeding and printing nothing that matches, no source restarting, and every line
looked at. The time begins once every probe is well, in a run that began after the wait did, so `--steady_ms 1` waits
until they are; ignoring how a probe ended keeps its failure from stopping the wait, and does not make it well. A source
that has failed and is not run again ends the wait at once: drop it, add it again, or ignore it. A source that ended
with status 0 is no trouble. One that is silent may be idle or stuck, which a wait cannot tell: the reply names those
that printed nothing for half of the time or more.

A pattern is a regular expression in [regex-lite](https://docs.rs/regex-lite)'s syntax: `(?i)` ignores case, and there
is no look-around, for which `ignore` stands in. It is matched against each line as printed, without its colours, and
against how a run ended: `build=exited 0`, `api=was killed`. What `ignore` matches, a line or an end, stops nothing, so
`--ignore '*=exited 0'` alone waits until every source has ended, or one fails. Lines that `ignore` matches are only
counted.

`new` stops at a line of a kind no reply has told of its source yet, for trouble that cannot be named beforehand. It
looks at every source, whatever `match` names. Lines of one source that differ only in numbers, ids, times and IPv4
addresses are of one kind. A number from 100 to 599, 000 or 0 that stands alone may be a status, so a 500 is not of a
kind with a 200, unless that place in the line has held other numbers too, as a duration's has. `new` has limits:

- Trouble that a source has printed before is not new when it comes back. Match what you know.
- A number that grows is not seen: `errors: 0` is of a kind with `errors: 7`, and `exit code 0` with `exit code 1`. Match
  `errors: [1-9]`. A count may be taken for a status: `473 rows` after `260 rows` is new, once.
- An id without a digit is a word, such as the end of some pods' names.
- A log whose words vary with every line, such as names or weekdays, prints a new kind each time. The last 1000 kinds of a
  source are remembered, so one it has not printed for long may be new again.
- It needs the usual lines first: let the source print some, as `tail -n 1000 -F` does.

`from_now` passes over the unread lines, and says how many there were, how many matched, which kinds among them are new,
which are known from then on, and how any probe turned. Use it before the change you wait for: after it, what it did may
be among them.

What comes within 400 ms after a match is told with it, until its source is quiet for 100 ms, so a stack trace comes
with its first line. It is not passed: another pattern still finds it, and the same one finds what was not shown whole.

After you edit a file that a watcher rebuilds, `from_now` leaves out the result from before the edit. What the new run
has printed by then is told as passed over.

## What a reply tells

```
$ watch-harness wait --new --match '*="status": 5' --steady_ms 15000
  580x #602-#1790 3.04s-9.01s client: {"ts": "19:58:45.237", "level": "info", "path": "/price", "status": 200, "ms": 10}
  295x #603-#1791 3.05s-9.02s web-1: {"ts": "19:58:45.245", "level": "info", "msg": "served", "status": 200, "ms": 33}
  8x #644-#1774 3.25s-8.94s web-1: {"ts": "19:58:45.165", "level": "info", "msg": "checkpoint complete", "ms": 440}
  …
> #1792 9.02s web-1: {"ts": "19:58:45.246", "level": "info", "msg": "price feed behind, answering from cache", "age_s": 31}
sources at 9.42s, 19:58:45 UTC:
  web-1: running, 323 new, last 0.01s ago
  web-2: running, 322 new, last 0.01s ago
  client: running, 619 new, last 0.00s ago
  health: succeeds for 6.38s, last 0.38s ago: ok v1
[changed: web-1 printed a new kind of line at 9.02s]
```

Up to 24 lines are told as they are. More are told by kind: up to 16 kinds, each by its newest line, how many there were
and where. What is new goes first, of each source in turn, and then what is known. Of usual lines, of which there were
10 or more, up to 6 kinds are told, in short: those of which there are the most compared with the last time. The rest is
only counted. The reply says how many new kinds it does not tell and where, to `read`; they are still new to a later
wait, unless they are usual.

The detail begins with what stopped the wait. Then it says what else became of a source, and what the wait did not see:
lines a source printed faster than they were read, and the time it restarted. "Nothing matched" is only said once every
line printed until then was looked at. If that takes more than 3 s past its time, the wait stops and says so. A wait
that found nothing says where the last match was, if an earlier wait passed it.

Lines are in the order they were read. Of two sources that print at the same moment, either may be first, by some 10 ms,
or by some 0.5 s while a call looks at many lines.

A line after a name and a colon is what the source printed; without the colon it is what became of it: `api exited 1`.

Each source keeps its newest 4 MiB of lines, so one that floods pushes out only its own; with 16 that do, the daemon
takes some 80 MB. A line of more than 64 KiB, or that has not ended after 0.5 s, as a prompt does not, is taken in
pieces, and no pattern matches across two. Blank lines, escape sequences and control characters are left out, and a
carriage return ends a line.

`facts` holds, for a `wait`, `now`, the `line`, `source` and `pattern` it stopped at, the `exit` status if that was how
a run ended (128 and the signal for one that was killed), and how many lines are `unread`; for a `read`, how many were
`matching` and `shown`, and the `next`; for `sources`, each one's `name`, `running`, `runs` and `exit`. `trace` is
empty: what happened on the way is the view.

## Policy

| Field | |
|---|---|
| `allow` | The only commands that may be sources, each as its words: `tail -F /var/log/app.log`. A last word `*` allows any further arguments. Any command, if not given. |

An allowed command runs as the harness's user with its environment, and `*` lets through every option the command has.
With `kubectl get *` a mind can send the kubeconfig's token to a server of its choice, and `sh *` allows everything.
Give commands whole where you can. The words are split at spaces, and quotes are taken as they are, so an argument that
holds a space cannot be allowed: put such a command in a script that nobody else can write, and allow that. A policy
does not limit how many sources there are or how often a probe runs.

## Sessions

`schema` reports `"sessions": "independent"`: each daemon runs commands of its own. A session serves one call at a time,
so what is followed cannot be read during a wait: wait in shorter stretches, or follow it in a second session too.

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

It needs Linux 5.3 or later, and util-linux's `setpriv` and `setsid`, which small images lack: they are in the package
`util-linux`, and on Alpine in `setpriv` and `util-linux-misc`. The binary runs where the C library is as new as where
it was built. For anywhere else build it with `--target x86_64-unknown-linux-musl`, which needs no library. Besides the
kit's dependencies it uses `regex-lite` for the patterns, which looks at some 300,000 lines a second, where `regex` is
faster and would more than double the binary; and `rustix`, to wait on a command's output and exit at once and to signal
its process group without `unsafe`.
