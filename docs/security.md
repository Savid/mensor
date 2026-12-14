# Security

What mensor keeps from the commands a model runs, and who may reach a mind.

## Commands

A hand is not a sandbox: a command reaches whatever the hand's process can,
so confine the hand. `mensor run` puts commands beside the model's key;
elsewhere run the host and each hand apart, or in containers as
[examples/docker](../examples/docker) does.

Commands start without the host's token, model keys or the store's URL. On
Linux every mensor process makes itself non-dumpable as it starts, so its
user's other processes, commands included, can neither read its
`/proc/<pid>/environ` and memory nor attach a debugger to it. A hand's jobs
die with it. Still open:

- a process of the same user already running, which can catch a binary as
  it starts;
- jobs left by a hand killed with SIGKILL;
- root with `CAP_SYS_PTRACE`, and macOS, where a process can read its
  user's other processes' environments;
- whatever holds the variables around mensor: a shell script, an init such
  as tini, a `docker exec` shell.

## Harnesses

Who does what is fixed. mensor discovers a harness's commands, supplies
its configuration, sends requests and asks its sessions to stop.
harness-kit owns the daemon: it creates it, knows its identity, holds its
lock, ends it and cleans up after it, and kills only a daemon whose
identity it can check. Each harness owns its environment, and enforces
its policy in it. mensor never looks for a daemon or signals one.

A harness runs as the hand's user, in the hand's directory, with a cleared
environment: `PATH`, `HOME`, the locale, a few more and Android's own, and
only what `--harness-env` names besides. The hand's token and model keys
are never among them, for `schema`, requests or `stop`, and so never in
the daemon it starts.

Its policy, such as which apps or sites it may reach, is the hand's. It
is given with `--policy` on every run, the daemon starts under it and
keeps it, and a client with another is refused. A request may carry a
policy field, which the model sees and may set, but harness-kit lets it
only narrow the policy: a request that would loosen it is refused, and
harness-kit's conformance checks each harness for that. A harness that
declares no policy is refused one, rather than run without it. A harness
enforces its policy itself, so a policy is only as strong as that harness:
give a hand that holds a harness for confinement no `commands` or
`files`, which reach past it. Its session directory, `sock` included, is
the hand's user's, and whoever reaches `sock` drives the harness, within
its policy. By default it is outside the hand's directory, in
`<clones>/.state/<ID>/NAME`, where `.state` and each hand's `<ID>` are mode
0700, so neither a command in the directory nor a clone's copy of it
reaches the session's socket, lock or log.

A hand owns a session of its own only once it has sent a request through
it, and ends only the sessions it has driven: a hand pointed with
`--harness-dir` at a session another left leaves it be if it fails to
start, cannot reach its mind, or connects and is never asked to use it. A
clone's state folder is made for that clone alone, so whatever runs there
is its own: letting a clone go, or undoing one, always stops its sessions
before its folders are removed, even after a restart in which it drove
nothing. Mensor never deletes what it could not stop. A clone's copy, where
the daemon works, and its state, which holds harness-kit's record of the
daemon, are kept and the state is marked in each of these cases:

- a stop fails;
- the state holds a session of a harness the hand is no longer given,
  which mensor cannot stop because it never runs a program named in a
  session's record;
- the copy or state cannot be removed.

The copy is removed first and the state with its marker last, so a copy
is never started again for losing its marker. No hand is started on a
marked copy. The hand's next start looks only in its own clones folder: it
takes a marked state's ID only if it names one mind and one copy, derives
both paths from that folder and the ID, refuses any reached through a link,
stops the sessions again, and removes both only once every stop exits 0. No
path is recorded, so a copied or moved clones folder never reaches back into
the original. Only a path that is not there counts as absent. One that cannot
be read for any other reason keeps its clone as it is, neither started nor
removed, and the error is logged. A copy of a clone that failed to start,
which can be neither removed nor renamed, is marked left over in its state
instead. Only if that also fails is it left to the operator, with an error
logged, since it could then be started again.

A harness whose sessions are shared, such as one that drives a phone's
screen, gives every session the same thing to act on. A hand with one
does not offer `clone`, so its mind is offered neither `fork` nor
`clone_hand` for it and two minds do not drive it at once, unless
`--harness-share` says they may.

## Tokens

With `MENSOR_TOKEN` set, every request needs `Authorization: Bearer <token>`,
and a hand sends its own `MENSOR_TOKEN`. The host's reaches every mind;
give a mind's hands one for it alone:

```bash
hand_token="$(mensor token --mind m)"   # MENSOR_TOKEN holds the host's
MENSOR_TOKEN="$hand_token" mensor hand --mind m --hand a1 --url wss://mensor.example/v1/attach
```

A token is as strong as a shell on every hand of the minds it reaches: it
can prompt them. A token for `m`:

- reaches `m` and all its children: it can prompt and interrupt them,
  release their hands, read their histories, and connect as any of their
  hands, replacing it;
- gets 403 for any other mind, and a hand that uses it for one is closed
  with 4006. `GET /v1/minds` lists only `m`'s, and `PUT` may make a mind `from` only one it reaches;
- is stored nowhere: a new `MENSOR_TOKEN` ends them all;
- separates only hands run as another user or machine: a hand of the
  host's user can read its store;
- belongs outside a hand's directory, where the model reads.

## Without a token

The host trusts every process on its machine. It listens only on loopback
and answers 403 to a `Host` that is not `localhost` or a loopback address,
or an `Origin` that is sent and is not, so a web page can't reach it by DNS
rebinding. The host also refuses requests marked `Sec-Fetch-Site: cross-site`,
since a page can load an image without sending an `Origin`.

An image a hand returned is served with `X-Content-Type-Options: nosniff`,
`Content-Security-Policy: sandbox` and `Cross-Origin-Resource-Policy:
same-origin`. These headers prevent content sniffing, restrict script
execution and keep other sites from embedding the image.

Off loopback, set `MENSOR_TOKEN`, put TLS in front, and have hands dial
`wss://`. A Postgres store is reached over TLS unless its URL says
`sslmode=disable`: see [postgres.md](postgres.md).
