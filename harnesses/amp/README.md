# amp-harness

[Amp](https://ampcode.com) threads behind the [harness contract](../kit/HARNESS.md).
A thread is an Amp agent working on its own in an orb, Amp's cloud sandbox, on one project, through Amp's
[Threads HTTP API](https://ampcode.com/api/external#threads-create) (`/api/v2`, December 2026), as the owner of
`AMP_API_KEY`, which must be a personal access token: the API refuses the CLI's own sign-in with 401.

The harness starts threads, sends them follow-ups, waits for them to settle and reads their answers. It keeps a ledger
of what it started, so a `key` used again gives its thread back, after a restart too. See [Keys](#keys) for the limits.

It drives orbs only. To run Amp on this machine, drive the `amp` CLI interactively with
[tty-harness](../tty): its execute mode (`amp -x`) stalls part way through most turns.

```sh
export AMP_API_KEY=…   # a personal access token: amp.api:threads:write, threads.meta:read, threads.contents:read
P='{"sandbox": "isolated", "labels": ["harness"], "preamble": "Do not push or open pull requests.\n\nThe task:\n\n"}'
amp-harness --policy "$P" thread_start --project acme/web --key flaky-test 'Find why test_x is flaky and fix it'
amp-harness --policy "$P" thread_wait                # until a thread settles, with its answer; 120 s at most
amp-harness --policy "$P" thread_send --thread T-… 'Now add a regression test'
amp-harness --policy "$P" thread_send --queue --thread T-… 'Then summarize your changes'   # after its running turn
amp-harness --policy "$P" thread_read T-…            # its state and last answer
amp-harness --policy "$P" thread_halt T-…            # stop it and every thread under it
amp-harness --policy "$P" thread_halt                # stop all of this session's
amp-harness --policy "$P" threads                    # what this session started, as last seen
amp-harness stop
```

An exchange, against the test suite's stand-in for Amp's API:

```
→ amp thread_start {"key":"e2e-1","project":"acme/demo","prompt":"Say hello."}
  thread T-e2e1 started: https://ampcode.com/threads/T-e2e1
  It works on its own; thread_wait for its answer.
→ amp thread_wait {"threads":["T-e2e1"]}
  T-e2e1 (e2e-1) is idle after 4 s: https://ampcode.com/threads/T-e2e1

  T-e2e1:
  Hello from the fake orb: the answer is 42.
```

## Commands

| Command | Input | Stops with |
|---|---|---|
| `thread_start` | `prompt` (operand), `project`, `key`, `size`, `provider`, `model`, `effort`, `title` | done: the thread, `starting`; refused (Amp has not said whether the key's last start made its thread; the day's or the concurrent count reached; no `AMP_API_KEY`); error (Amp's: 400, 401, 402 out of credits, 403, 404, 5xx, or no answer) |
| `thread_send` | `thread`, `text` (operand), `queue` | done; refused (not a thread of this session, nor under one; a settled thread while the concurrent count is reached; 409, the thread archived) |
| `thread_wait` | `threads`, `timeout_ms` (120000, at most 600000), `chars` (4000) | done as soon as one settles idle with no thread under it at work, with its answer; changed when a follow-up is missing or a turn is interrupted, ends incomplete, fails, is archived, waits for approval, as does a thread under it, or is gone (404, or too long to read), or when a working thread may be under it; bound (none in time) |
| `thread_read` | `thread` (operand), `chars` (at most 100000), `timeout_ms` (60000) | done: its state and last answer, or its words so far; changed (interrupted, incomplete, failed, archived, missing follow-up or gone, or a working thread may be under it); bound (Amp did not answer in time) |
| `thread_halt` | `thread` (operand; without it, all of the session's), `timeout_ms` (60000) | done: Amp has shown all idle for 10 s; refused (not a thread of this session, nor under one; none started); changed (some may still work, or are yet to start, named); bound (none works, but the time was too short to tell) |
| `threads` | | done: the ledger, with no request to Amp |
| `stop` | | done: the daemon ends; the threads keep running |

`provider` is where the orb runs: `builtin`, or the name or id of a self-hosted provider, whose own sizes `size` then takes.
`effort` is how hard the model reasons: `none`, `minimal`, `low`, `medium`, `high`, `xhigh` or `max`.

Exit codes: 0 done, 2 changed or bound, 1 error, 64 refused.

A 429 from Amp (such as more than 100 creates or messages a minute) is refused: nothing was done, and trying later may
work. `thread_wait` waits it out instead.
`facts` holds a thread's `thread`, `key`, `url`, `project`, `model` (if Amp gave it), `state` (a `Known`: `seen` by
this call, or `remembered` from an earlier one, `at` ms since the ledger began), `settled`, `woken` (it works again
though it had settled and this session sent it nothing), `helpers` (once its own turn is over, the threads under it
that work or ended a turn within 10 s), `unresolved` (threads that may be under it and work, and why that cannot be
told), `under` (for a thread this session's started, instead of `key`), `elapsed_s` from the
message it is answering until it settled, or until now, and on an answer `reply_chars`, its whole length, and
`truncated`.
`thread_wait` and `threads` give `{"threads": […]}`. A halt gives `interrupted`, those it sent an
interrupt; `working`, those that may still work, and why; and `unresolved`, working threads of the account that may be
among them, and why that cannot be told. Other replies give one thread's facts.

A thread with more than 40 pages of messages since the last one sent is not read to its end, and does not settle: a wait
is `bound` on it unless another thread is ready.
Every status line comes first, then each answer under its thread's id. A thread Amp no longer has, or answers too
long to read, is `gone`: reported once, then settled, and counted against no cap.

## Keys

A key names one task in one project, among all the sessions of the key's owner. A start under a key used before sends
nothing: it gives the thread back with the prompt, sandbox, labels and preamble that thread was started with.

The ledger answers first. It keeps the last 200 threads, helpers taken in going first. Past them, or without the ledger, the harness looks for the
key's label among the 200 threads the owner's list shows first. A thread it started has the label too, and leads to it.
Archived threads are left out, and the list may miss one that is updated meanwhile. A key whose thread is missed starts
another. So do two sessions that start a new key at the same moment, since Amp's create takes no idempotency key.

A start that gets no answer, or a 5xx other than 503, may still have made its thread, so the harness notes it in the
ledger before it asks. For two minutes, by this machine's clock, that key starts no other thread, and the start counts
towards `max_threads` and `max_concurrent`. The same start again finds the thread once Amp lists it.

## Follow-ups and interrupts

`thread_send` steers: a thread that is working gets the message in its running turn, at its next chance. With `--queue`
it comes after that turn. Either starts a turn when the thread is idle. A steer can overtake a queued message.
The harness shows the last visible turn. If a follow-up is still missing, `thread_wait` returns `changed` once per
fresh state report and keeps the thread unsettled. `thread_read` can still show later answers. Amp does not say what
is queued, so a follow-up still missing after the thread has been idle or failed for a minute is taken to have been
removed. The thread settles and gives up its `max_concurrent` slot. An idle thread settles as `undelivered`.
A failed thread stays in `error`. In both cases `thread_wait` returns `changed` and reports the missing follow-up.
Reading the same report again preserves that outcome, even after a restart. A message that arrives after expiry
counts as a prompt from outside this session.

A follow-up's message ID comes from its thread, send number and text. An immediate retry after a failed send
uses the same ID, including after a daemon restart with the ledger intact. Amp takes that ID once. A later
successful send advances the number.

## Threads under a thread

An agent can start threads of its own. Its turn ends while they work, and the report of each wakes it. So a thread
settles only when nothing under it works, nor ended a turn within the last 10 s, by this machine's clock: its report may
be on its way. Until then its state is `helpers_working`, archived or not. One of them that waits for approval ends a wait
once.

`thread_read`, `thread_send`, `thread_wait` and `thread_halt` take such a thread too: one whose `parentThreadID` leads,
over any number of threads, to one in the ledger. Every other thread of the account is refused, and so is one whose way
up cannot be read. Amp takes the parent from a thread whose own is deleted: after a restart it is out of reach then, but
by its own id if this session has named it before.

Every working thread of the account is this session's, or not, or it cannot be told, because its metadata or that of a
thread above it cannot be read. The last is never taken for idle, nor touched, and is named under `unresolved`: a halt is
not `done` while one works; a wait looks once more, then gives the answer as `changed`, as a read does at once; a start
or a follow-up goes ahead and names it in its `trace`, as not counted towards `max_concurrent`. Within one command it is
asked for again after 1 s, 2 s and so on, to 32 s.

`thread_halt` stops a thread and all under it. It reads what works from the snapshot that
[the live list](https://ampcode.com/api/external) opens with (`GET /user/threads/events`), which by Amp's word does
not trail the agents, and [interrupts](https://ampcode.com/api/external#threads-interrupt) that, the furthest down first. It looks
again every 2 s and interrupts whatever works then, be it a thread just started, one woken by a report, or one whose
interrupt failed: at most five times each, failures not counted. It asks for the ways up at once, for 3 s a look at most.
It ends once nothing has worked for 10 s, or at its deadline, when it says what may still work.

The live list has a thread only from its first report on. Before that, for ten minutes from its start, one is found among
the 50 threads that [the plain list](https://ampcode.com/api/external) shows first (`GET /user/threads`) and counts as
working, for a wait too. One that Amp does not list yet, or further down, is missed. A thread of
this session that has not taken up its last message counts as working too, for ten minutes after a start and one minute
after a follow-up. A thread silent
for longer is taken as idle, and a halt names those of this session. A start that Amp did not answer keeps a halt of all
from being `done` for two minutes; after that the halt says nothing of it.

The end of a session leaves its threads running, and spending credits, so halt them before `stop`.

- `done` says that all are idle, not that they stay so. A person can write to one, and a thread can have set itself a
  [schedule](https://ampcode.com/docs/orbs/automations) or a webhook, which Amp's API neither shows nor removes.
  `thread_wait` finds a thread of the ledger that works again, and marks it `woken`.
- A turn that anyone starts during the halt is stopped too. Messages still queued stay queued, and may start one later.
- A failed thread counts as idle, though Amp may retry it on its own.
- The live list covers threads updated in the last 24 hours.
- Amp gives no parent for a thread that one in another workspace started: a halt does not find it.

## Activity outside this session

A person or another thread may write to a thread, or stop it. The answer given is the one to the last prompt, and
`external_prompt` is set when that prompt was not this session's. A turn that was cut short settles as `interrupted`, or
as `incomplete` if its last message just breaks off or it has been idle for a minute with no answer, and the reply is
`changed`. A thread archived before its turn ended settles as `archived`: archiving stops its agent. `thread_wait` skips
a settled thread unless it works again: `thread_read` shows what came since.

## Policy

| Field | Means |
|---|---|
| `sandbox` | The orb sandbox profile every thread runs in (`orbSandbox`), such as `isolated`. Requires sandbox modes on the account. Without it, the orb is not sandboxed. |
| `labels` | Labels every thread carries, besides its key's. |
| `preamble` | Text put before every thread's first message, such as what it must not do. Without it, nothing. |
| `max_threads` | The most threads started in one UTC day. Without it, no limit. |
| `max_concurrent` | The most threads at work or not yet settled at once, those under them and a follow-up to a settled one included. It holds back this session's starts and follow-ups, not the threads an agent starts. Without it, no limit. |
| `api` | The API's base URL, for a workspace with its own domain (`https://ampcode.com/api/v2`). A thread found again gets its URL on this host. |

The counts are of this session's threads, not of the account: another session, or Amp's own app, starts threads the
harness does not count.

Every thread is `private` and carries the label `mk-<hash of its project and key>`.

`sessions` is `shared`: every session acts on the same account, its threads and its credits.

## How it works

- **The API through `curl`.** TLS without a crate, and no async runtime. The key and the body go to `curl` on its
  standard input as config lines (`--config -`), not in its arguments. `curl` gets `-q` first, so it reads no
  `.curlrc`, and `--globoff`. A request
  takes 30 s at most and never past the call's own deadline; an answer holds 8 MiB at most. GETs and follow-ups are
  tried up to three times, 1 s apart, within the deadline, never a create.
- **The ledger.** `ledger.json` (0600) in the session directory, written whole and renamed, and only when it changed:
  each thread's key, project, URL, the follow-ups it has taken, the message it is answering, its last state, and the
  cursor of the page holding that message. Past 200 threads, the oldest settled helpers go, then the oldest settled
  threads. A thread found again by its
  label is read for the follow-ups visible in its messages. Losing the ledger also loses pending IDs and silent
  interrupt records. A retry after ledger loss can duplicate a message and a read can show a previous answer.
- **Settling.** Amp reports a thread's state up to about ten seconds late, and the old state stays until then: a
  thread idle before a follow-up still reads `idle` after it. So `idle` counts only once the thread's messages show how
  the turn after the last prompt ended, or a newer idle report follows an interrupt of a delivered turn. The
  report must cover the newest message since the last visible send. Only when none of these messages has
  a timestamp does the harness compare the report to the start of the POST, allowing 2 s for clock differences.
  An approval stops a wait once with the last words or tool call and the approval URL.
  A failure before delivery also stops a wait once. `thread_wait` looks every 2 s for 20 s, then every 5 s,
  and rides out three rounds in a row that Amp does not answer, backing off. It ends once its caller has gone, and the
  next one tells what it would have, or once a `stop` waits.
- **Answers** are the text blocks of the agent's last message with text after the one sent. Amp keeps only a
  message's `messageID`, `messageVersion` and `createdAt` stable, so `role` and `content` are read leniently. Past
  `chars`, an answer keeps its first quarter and its end, and says how much was cut.

## Building

From the repository's root:

```sh
cargo build --profile harness --locked -p amp-harness   # target/harness/amp-harness
make check-harnesses
```

`--release` is the workspace's release profile, built for size (opt-level `"s"`); a harness's binary is built with
`--profile harness` (opt-level 3), as `make build-harnesses` builds them all.

The tests run against a fake Amp on a loopback port, with no network, and need `curl` and `sh` on `PATH`; they take
about ten seconds. Dependencies are harness-kit, serde and serde_json; HTTPS is `curl`'s.
