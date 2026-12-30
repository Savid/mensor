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
- jobs left by a hand killed with SIGKILL, or that a command put in a
  session of their own, as `setsid` does (not on macOS, see below);
- root with `CAP_SYS_PTRACE`, and macOS, where a process can read its
  user's other processes' environments;
- whatever holds the variables around mensor: a shell script, an init such
  as tini, a `docker exec` shell.

On macOS, 14.2 or later, a hand's commands are supported for a person
logged in at the Mac's screen who starts the hand there, in Terminal or from
an app. They run in a temporary launchd job of the hand's own, started with
the first command and removed as the hand ends. The hand then kills whatever
that job started, detached or not, which it tells by the job's *coalition*,
a mark macOS gives every process and only root can change. If the hand is
killed, the job does this itself, and the next hand to run a command removes
the job. The hand's environment reaches a command through a private pipe,
never the job's file, its arguments or launchd's record of it. What an
earlier command left running can read that pipe, and answer in a later
command's place. Reading a coalition is a private call of Apple's: on a
macOS where it is missing or answers oddly, commands are refused. Not ended:

- work a command hands to another service, such as `open`, `launchctl`,
  `at` or Docker;
- processes of another user, such as root's through `sudo`: the hand logs
  that they are left;
- a program that forks and exits faster than processes can be listed;
- a hand killed after a command killed `bash`, the job's own program, until
  the next hand runs a command.

A command there has none of the privacy access given to Terminal, as it is
launchd's child. The job's first process is the program that holds the hand,
run again, so macOS asks in that program's name, once, when a command first
reads a protected folder such as Documents or Desktop, or reaches another
device on the
[local network](https://developer.apple.com/documentation/technotes/tn3179-understanding-local-network-privacy).
The answer counts for every command of that program's hands, and for the
program itself. macOS knows a program by its signature: one built without a
signing identity is another program after each build, and is asked for again.

## Harnesses

Who does what is fixed. mensor discovers a harness's commands, supplies
its configuration, sends requests and asks its sessions to stop.
harness-kit owns the daemon: it creates it, knows its identity, holds its
lock, ends it with everything it started, `setsid` or not, and cleans up
after it, and kills only a daemon whose identity it can check. Each harness owns its environment, and enforces
its policy in it. mensor never looks for a daemon or signals one.

A harness runs as the hand's user, in the hand's directory, with a cleared
environment: `PATH`, `HOME`, the locale, a few more and Android's own, and
only what `--harness-env` names besides. The hand's token and model keys are
never among them, for `schema`, requests or `stop`, and so never in the
daemon it starts. On macOS that daemon is a launchd job, as a hand's
commands are, with what [the contract](../harnesses/kit/HARNESS.md) says it
cannot end.

Its policy, such as which apps it may not reach, is the hand's. It
is given with `--policy` on every run, the daemon starts under it and
keeps it, and a client with another is refused. A harness that
declares no policy is refused one, rather than run without it. A harness
enforces its policy itself, so a policy is only as strong as that harness:
give a hand that holds a harness for confinement no `commands` or
`files`, which reach past it. Its session directory, `sock` included, is
the hand's user's, and whoever reaches `sock` drives the harness, within
its policy. By default it is outside the hand's directory, in
`<clones>/.state/<ID>/NAME`, where `.state` and each hand's `<ID>` are mode
0700, so neither a command in the directory nor a clone's copy of it
reaches the session's socket, lock or log. Where the system refuses
socket files, as Android does to the shell user, the socket is an abstract
one that no directory guards: any process of the hand's user in its network
namespace can drive the harness, and no other user's can.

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
does not offer `clone`, so its mind is offered none of `fork`, `spawn`
and `clone_hand` for it, and two minds do not drive it at once, unless
`--harness-share` says they may.

## Tokens

With `MENSOR_TOKEN` set, every request needs `Authorization: Bearer <token>`,
and a hand sends its own `MENSOR_TOKEN`. The host's reaches every mind;
give a mind's hands one for it alone, or each hand its own, to revoke
one without the others:

```bash
hand_token="$(mensor token --mind m)"   # MENSOR_TOKEN holds the host's
MENSOR_TOKEN="$hand_token" mensor hand --mind m --hand a1 --url wss://mensor.example
```

A token is as strong as a shell on every hand of the minds it reaches: it
can prompt them. A token for `m`:

- reaches `m` and all its children: it can prompt and interrupt them,
  release their hands, read their histories, end them, and connect as any
  of their hands, replacing it;
- deletes none of them, and revokes no token: only the host's own does, so
  that a command that finds a hand's token cannot remove the record of what
  it did, or shut the other hands out;
- gets 403 for any other mind, as does a hand that dials one with it.
  `GET /v1/minds` lists only `m`'s, and `PUT` may make a mind `from` only one it reaches;
- is stored nowhere: a new `MENSOR_TOKEN` ends them all, and one ends by
  itself or is revoked, as below;
- separates only hands run as another user or machine: a hand of the
  host's user can read its store;
- belongs outside a hand's directory, where the model reads.

### Expiry

`mensor token --mind m --expires 12h` makes a token that ends by itself. The
time is a number and `s`, `m`, `h` or `d`, from now. Without it a token
never expires.

### Revoking one

Every token has a name, its first two parts, such as `m.3fa9c21b`. `mensor
token` tells it on standard error, the host logs it for each hand that dials
with one, and it is no secret. Revoke the token by it, with the host's own:

```bash
printf 'authorization: Bearer %s\n' "$MENSOR_TOKEN" |
  curl -X DELETE https://mensor.example/v1/tokens/m.3fa9c21b -H @-
```

It is refused at once, and the 204 comes when nothing it asked is still to be
done. A request under way gets 401, though what it asked may have been done.
Every other token, and all that runs, is left as it was.

- A name no token has gets 204 too, as the host keeps no list of those it
  made: check that the token now gets 401.
- After a 500, ask again: the store has not kept that the token is over. A
  host refuses it until it next starts, and on Cloudflare it is still good.
- The name is kept in the store. With another store, one put back from a
  backup, or none (`--store` or Postgres), the token is good again: set a new
  `MENSOR_TOKEN` with it.

If the token leaked, search the host's log for its name. Whoever had it may
have joined hands of their own, which the mind still counts on: `release`
each you do not know. They may also have joined as one of yours, which ended
then: start that one again.

### When a token ends

One that has expired or was revoked gets 401. What it opened ends then too:
an event stream, and a hand's connection, closed with 1008. The hand dials
again, gets 401 and ends, and so does all it runs: its commands, its clones
and its harnesses' sessions. A hand that cannot reach its host runs on until
it can. So give a hand that is to stay a token that outlasts it, or one made
without `--expires`.

Start the hand as before with a new token, and it carries on: it takes up its
clones' copies, and the calls it had not answered are unknown to its mind.
Its harnesses start afresh, so a terminal, or every mind of a mensor-harness,
is gone. Until it is back, its mind waits for it, or `release` lets it go and
uses its name up.

To change a token that is still good, lose nothing by the order:

1. Make the new token.
2. Wait until the mind and its children are `idle`, with no `background`.
3. Stop the hand, and once its process has ended, start it with the new one.
4. Revoke the old one.

## Deleted text

`DELETE /v1/minds/{m}` removes a mind's text from the store, so no request
reads it again. What is left on the disk depends on the store:

- **SQLite.** The deleted rows are overwritten with zeros and the log
  (`-wal`) emptied before the request is answered, or as the host next
  starts if it was killed first. **Scraps can still be read from the
  file**, a whole short prompt or a few hundred bytes of a longer one:
  SQLite leaves copies of some rows it once moved in the unused part of
  pages that hold other minds' rows too. Something else reading the file
  during the delete, or a write to it that fails, can also keep the log
  from being emptied. The text then stays in the log and the file until a
  later delete or start empties it: the delete still succeeds, the host
  still starts, and each logs a warning. The file does not shrink: what is
  stored later reuses the space.
- **Postgres. The text stays in the database's files** until a vacuum, and
  what is stored after it, have written over it, and in its write-ahead log
  and archives for as long as those are kept.
- **Cloudflare.** The deleted rows are overwritten with zeros, but **whole
  messages and small images can still be read from the object's database**.
  SQLite leaves copies of rows it once moved in the unused part of its pages,
  and Cloudflare allows no statement that clears it. Up to 4 KB may stay of
  each message, image, file and system prompt: all of a short one, and the
  start of a longer one, or of each 4 MB of it. A prompt's `key`, a file's path
  and what a file held before may stay whole at any length. They stay for as
  long as the worker has the object. And all of it can be got back for 30 days:
  whoever may edit the worker can
  [export](https://developers.cloudflare.com/durable-objects/observability/export-database/)
  or [restore](https://developers.cloudflare.com/durable-objects/api/sqlite-storage-api/#pitr-point-in-time-recovery-api)
  an object's database as it was at any time in them.

To remove the rest from a host's disk and shrink the files, rewrite them after
the delete. For SQLite, stop the host and run `sqlite3 FILE VACUUM`. For
Postgres, run `VACUUM FULL items, minds, settings`, which stops the host's
reads and writes until it is done.

Neither reaches backups, snapshots, replicas, or what a disk keeps of blocks
it has freed. Nor does a delete reach what a hand's commands wrote where
they ran, what the model's API keeps, or other minds' histories: a parent's
holds what it said to a child, and heard from it.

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
