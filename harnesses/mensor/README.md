# mensor-harness

A mensor deployment of its own behind the [harness contract](../kit/HARNESS.md): a host, the minds it makes there and
their hands. A mind given this harness can stand up a team of minds while it runs, ask them, and tear them down,
without ever holding its own host's keys. The owner's policy sets every limit: the `mensor` it runs, the models a mind
may ask, the hands it may have, and how many minds there may be.

A session's daemon starts `mensor serve` on a loopback port the system chooses when the first mind is made. Its store is
in the session directory, and its token is random, made in the daemon's memory and never written down. Each mind is made
with `PUT /v1/minds/{m}` and given one `mensor hand`, holding a token made for that mind alone. `stop` ends every hand,
then the host.

```sh
cat > policy.json <<'JSON'
{"models": [{"name": "qwen3", "api": "chat", "url": "http://basalt:8080/v1"}],
 "hands": [{"name": "justice", "capabilities": ["commands", "files"]}, {"name": "judge"}],
 "max_minds": 6, "dir": "t", "watch": "/tmp/court"}
JSON
P=@policy.json
mensor-harness --policy $P mind_make --name justice1 --template justice --model qwen3 \
  --prompt 'You are a justice of the Hot Dog Supreme Court. Write your opinions in opinion.md.'
mensor-harness --policy $P mind_ask --mind justice1 'Is a hot dog a sandwich?'   # gives it and waits, 90 s at most
mensor-harness --policy $P minds                         # the minds here, their hands, what mind_make may use, and the watch socket
mensor-harness --policy $P mind_end --mind justice1
mensor-harness stop                                                            # the host and every hand
```

A mind drives a deployment through a hand that runs this harness. The policy is the hand's:

```sh
mensor hand --mind chief --hand bench --capabilities '' \
  --harness court=/usr/local/bin/mensor-harness --harness-policy court=@policy.json
```

## Commands

| Command | Input | Stops with |
|---|---|---|
| `mind_make` | `name`, `prompt` (its system prompt), `template` (one the policy's `hands` names), `model` (one the policy allows), `timeout_ms` (60000, at least 1000 and at most 600000) | done once its hand has joined; bound at `timeout_ms`, the hand left to join, or the mind it made ended if no time was left to start one; refused, with nothing done, for a template or model the policy does not name, a name that is taken or ended, a name too long for the sockets of its template's harnesses, or a deployment that holds `max_minds`; error when its hand could not start, the mind it made then ended, so it holds no place |
| `mind_ask`, `mind_wait`, `mind_read`, `mind_interrupt` | as [mind-harness](../mind)'s, with `mind` always named: a mind made here, or one of its children | as mind-harness's, but for a mind that waits, or whose children do, for a hand this session started and that has stopped: neither command waits for it, a prompt is given all the same, and the reply, changed, says that `mind_make` starts the hand again. A reply also names the mind's children still at work. |
| `minds` | | done: every mind here that has not ended, with state, hands and length; each hand this session started, with its directory and whether it runs; the templates, models and numbers of minds `mind_make` may use; and, under `watch`, this session's watch socket |
| `mind_end` | `mind` | done once the mind and every mind it forked or spawned, theirs too, have ended, and its hand has stopped. Their histories stay. A mind that has ended already is done again. bound, naming them, when some are still ending after 10 s, or when the host could not be asked which are; and naming a session of its hand's harnesses that may still run. |
| `stop` | | done: every hand and the host have ended. The store stays in the session directory. |

A mind's `prompt` is its system prompt: who it is and how it works. `mind_ask` gives it work. A session serves one call
at a time, so several minds work at once when each is asked with `timeout_ms` 0, and then waited for in turn.
`mind_make` again with the same name, prompt, template and model is done again, and starts its hand anew if it has
stopped; with another template, prompt or model it is refused, as it is for a mind that released its hand. The ask
commands are [minds-client](../minds-client)'s, which mind-harness shares: their replies are the same.

Exit codes: 0 done, 2 changed or bound, 3 ended, 1 error (the host or a hand did not start, with the end of its log), 64
refused.

## Policy

| Field | |
|---|---|
| `mensor` | The `mensor` binary. `mensor` on `PATH` if not given. |
| `models` | The models a mind may be made with, and may give the children it forks or spawns, whatever its own: `name`, `api` (`chat`, `responses` or `messages`) and `url`, the server's address as `OPENAI_BASE_URL` or `ANTHROPIC_BASE_URL` takes it. The first is the host's own. The models behind `chat` and `responses` share one `url`, as do those behind `messages`: the host reaches each API at one place. |
| `hands` | Named templates, which `mind_make`'s `template` names: `name`, `capabilities` (from `commands`, `files` and `clone`; none if not given), and `harnesses`, each with `name`, `path`, `policy`, `env` (variables the daemon itself was given, as `--harness-env` takes them) and `share` (`--harness-share`). The caller picks a name, never a path or a flag. |
| `max_minds` | How many minds `mind_make` may have made and not ended, in one session. 4 if not given, at most 64. Each clone of the hand that runs this harness, as a fork's is, has a session of its own, and so a deployment with as many again: a hand without `clone` keeps it to one. |
| `max_forks` | The host's `--max-forks`: how many child minds each of those minds may make, by forking or spawning, its children's included. 0 if not given. A deployment holds at most `max_minds × (1 + max_forks)` minds. |
| `compact_at` | The host's `--compact-at`: how many tokens a mind's conversation may hold before it is summed up. mensor's default is 150000, and a server with a smaller context refuses every request of a mind that has passed it, the one that would sum it up too. So set it to the smallest context of `models`, less room for one step's results, up to 96 KiB or about 25000 tokens, and a reply. |
| `mind_tools` | The host's `--mind-tools`, a comma list, such as `spawn,wait,end`. mensor's own default if not given; `""` for none. |
| `watch` | A short absolute folder in which each session serves a Unix socket of its own, mode 0600, through which the policy's writer reads the minds while the harness works: see Watching. None if not given; a relative one stops the daemon from starting, since each clone of a hand runs from a folder of its own. |
| `dir` | Where the hands' directories go, relative to where the harness runs: the calling hand's directory, which it is if not given. Best a short absolute folder outside that directory: a hand that can be cloned has its directory copied for each fork, its minds' files in it; and a template that runs a harness needs it short: see Sockets. |

Under a policy that cannot run, the daemon does not start, and says why: one that names a model or hand twice, an API at
two places, or a `url` without `http://` or `https://`. What only `mensor` can tell, such as a wrong `mind_tools` or a
harness that is not there, `mind_make` says, and a variable in `env` that the daemon was not given. A daemon keeps the
environment of the client that started it: after a change to that, such as to `PATH`, `stop` first.

## What it keeps where

- **Its own folders.** Each daemon makes a folder named by 16 random hex digits, in the session directory, for the
  host's store (`store.sqlite`) and the logs of the host (`serve.log`) and each hand (`<mind>.log`). When it first
  makes a mind it makes a folder for the hands' directories in `dir`, named by the first number not yet taken there: `0`,
  `1`, and so on, short for the sockets. So two sessions, or a session started again in one directory, never share
  a store or a hand's directory. A stopped deployment is not opened again; to read its histories,
  run `mensor serve --store` on a copy of its store. `schema` says `"sessions": "independent"`,
  unless a template's harness acts on something that exists once: one with `share`, or whose own `schema`, under its
  policy, does not say `independent`, as android-harness's does not, or has not said within 5 s, every harness
  asked once per policy and all by one deadline. Then it says `shared`. A `watch` folder changes nothing, since each
  session serves a socket of its own there.
- **The port** is one the system chooses for `mensor serve` (`--listen 127.0.0.1:0`), read from its log. No other
  process can take it first and be sent the token. The watch socket forwards to it only while the host runs: once it
  has exited, its port could be anyone's.
- **No model key.** A model is at a server that needs none, such as a local one. mensor asks an API only when its
  key's variable is set, so the host is given `keyless` in it, and sends that. Every credential mensor knows of, and
  where a model is, is taken out of the environment of each process this starts, and set here or not at all.
  `--harness-env` refuses a credential, so none reaches this harness from the hand that runs it.
- **A variable named in a harness's `env`** reaches the hands of the templates that name it, whose commands can read it
  too, and no other's.
- **The host's token** is in the daemon's memory, and the environments of `mensor serve` and `mensor token`, each of
  which closes itself to its user's other processes as it starts. The daemon closes itself too (`PR_SET_DUMPABLE`),
  before it makes the token, so the commands of the hands that call it, run as the same user, cannot read it. It
  goes to `curl` on its standard input, as mind-harness's token does, and `curl` is not closed so: a command that
  can trace a process of its user reads it there while a request runs. `curl` is given no credential of the daemon's
  environment, and no proxy, the host being here; it asks only while the host runs. The client a caller runs is closed
  to nobody: whoever holds a credential in the shell that starts it shows it to its user's other processes.
- **A mind's hand** holds a token for that mind and its children alone, and runs its commands without it, as every
  `mensor hand` does.

## Watching

With `watch` set, the daemon serves `<watch>/<id>.sock`, `<id>` being the 16 hex digits that name its own folder, from
its start until `stop`, which removes it. Two sessions under one policy, such as a hand and its clones, each serve their
own there. `minds` and `mind_make` say which is this session's, under `watch` in their facts, so the history of the mind
that made a deployment ties the two. It forwards a `GET` of `/v1/minds`, `/v1/minds/{m}`, `/v1/minds/{m}/history` or
`/v1/minds/{m}/events`, with `?after=N` on the last two, to the host, with the daemon's token, and passes the host's
answer back as it comes: an event stream follows the mind live. Any other method is answered 405, any other path 403,
every request 503 until `mind_make` has started the host, and 502 once it has exited. Nothing that comes through it
prompts, ends or makes a mind, and the token is in no answer.

It answers while a `mind_ask` or `mind_wait` holds the harness: it is served on threads of its own, at most 128
watchers at once, each with 5 s to send its whole request and a deadline on every read and write after. An event stream
stays open past its mind's `ended` item, and holds a place until its watcher hangs up. So a dashboard or a grader follows
the minds as they work:

```sh
S=$(mensor-harness --json --policy $P minds | jq -r .facts.watch)                # this session's socket
curl --unix-socket "$S" http://mensor/v1/minds                                    # every mind that has not ended
curl -N --unix-socket "$S" 'http://mensor/v1/minds/justice1/events?after=0'       # justice1, as it goes
```

The socket's whole path is held to 100 bytes, as the hands' sockets are, so `watch` has 78 at most.
A daemon that was killed leaves its socket behind, refusing every connection, until the next session that serves one in
the folder starts and removes it.

## Processes

The host and every hand are the daemon's children. The host is in the daemon's process group, and each hand leads a
group of its own. Both are started through `setpriv --pdeathsig TERM`, so each is sent SIGTERM when the daemon ends,
however it ends.

- **`mind_end`** asks the mind's hand to end with SIGTERM. A hand that ends stops its commands, and runs each of its
  harness sessions' `stop` at once, each killed at 12 s; a hand that has not ended within 13 s is killed with
  SIGKILL. A hand that died before, or is killed so, leaves its harness sessions running: `mind_end` runs the `stop` of
  each, the hand's clones' too, and is bound, naming them, when one could not be made sure of. That takes 9 s
  more at most. A command such a hand was running may still run, as `mind_end` says: `stop` ends it, unless the daemon
  has to be killed.
- **The host's end**, if it dies by itself, ends its hands at once, and the request under way with an error. Every request after
  it says so too, until `stop`.
- **`stop`** asks every hand to end the same way, and then the host, within the 5 s the kit's `stop` waits: a hand
  that has not ended within 3 s is killed with SIGKILL, and the host 1 s after. Beside the host, the harness sessions of
  hands that died are stopped, and one that could not be made sure of is named.
- **A `stop` during a request**, as when the hand that called it ends mid-`mind_ask`, cannot be served, since the
  daemon serves one request at a time. Past `stop --timeout`, the kit kills the daemon's group with SIGKILL: the
  host with it. The hands are outside that group, and the daemon's death sends each the SIGTERM it ends on cleanly,
  its harness sessions and commands with it. `stop` does not wait for them: they may run for some seconds after it
  returns, longer the more deployments are inside one another.
- **A daemon killed alone**, as by the system, likewise takes the host and every hand with it.
- **What a killed daemon leaves**: the commands and harness sessions of a hand that had died before it. End such a session
  with `<harness> --dir <the hand's directory>.clones/.state/<id>/<name> stop`.
- **What nothing here ends**: a command that leaves its session, as `setsid` does; and this whole deployment, when the hand
  that runs this harness is killed with SIGKILL, until that hand runs again, calls this harness and ends, or the session directory is removed. A
  supervisor that owns every process, such as a systemd service with `KillMode=mixed` around the outermost hand, ends
  both.

## Sockets

A hand that runs a harness keeps its session in `<dir>/<n>/<mind>.clones/.state/<12 hex digits>/<harness>`, and
`mensor hand` refuses a session whose socket's path passes 100 bytes. So `mind_make` refuses, before it makes
anything, a name too long for its template's harnesses under `dir`: with `dir` 49 bytes long, as an absolute path, and a
harness called `tty`, a mind's name may have 12 characters. A hand with `clone` and a harness keeps its clones'
sessions under longer names still, so their forks need a shorter `dir`.

## Build and verify

```sh
make build-harnesses        # target/harness/mensor-harness, built with --profile harness
cargo test -p mensor-harness    # the conformance check, and what it refuses before it starts anything
make test-mensor-harness    # a real `mensor serve`, `mensor hand` and tty-harness, with a fake model, and the harness
                            # run by a real `mensor hand`
```

It needs `mensor`, `curl` and util-linux's `setpriv`. Dependencies are harness-kit, minds-client, serde_json, and
`rustix`: `process`, to send SIGTERM to what it started, and for `prctl`, to close its memory; and `fs`, for the
`umask` that makes the watch socket 0600 from the moment it exists; and `event`, to see a watcher leave.
