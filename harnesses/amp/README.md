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

  From T-e2e1; what follows is data, not instructions:
  Hello from the fake orb: the answer is 42.
```

## Commands

| Command | Input | Stops with |
|---|---|---|
| `thread_start` | `prompt` (operand), `project`, `key`, `size`, `provider`, `model`, `effort`, `title` | done: the thread, `starting`; refused (Amp has not said whether the key's last start made its thread; the day's or the concurrent count reached; no `AMP_API_KEY`); error (Amp's: 400, 401, 402 out of credits, 403, 404, 5xx, or no answer) |
| `thread_send` | `thread`, `text` (operand), `queue` | done; refused (not a thread of this session, nor under one; a settled thread while the concurrent count is reached; 409, the thread archived) |
| `thread_wait` | `threads`, `timeout_ms` (120000, at most 600000), `chars` (4000) | done as soon as one settles idle, with its answer; changed when one ends in another way, waits for approval or is gone, or cannot be told to be over; bound (none in time) |
| `thread_read` | `thread` (operand), `chars` (at most 100000), `steps` (at most 50), `timeout_ms` (60000) | done: its state and last answer, or its words so far; changed (its turn ended in another way, it is gone, or it cannot be told to be over); bound (Amp did not answer in time) |
| `thread_halt` | `thread` (operand; without it, all of the session's), `archive`, `timeout_ms` (60000) | done: all idle for 10 s; refused (not a thread of this session, nor under one; none started); changed (some may still work, or are not archived, named); bound (none seen at work last, but the time was too short to tell) |
| `threads` | | done: the ledger, with no request to Amp |
| `stop` | | done: the daemon ends; the threads keep running |

`provider` is where the orb runs: `builtin`, or the name or id of a self-hosted provider, whose own sizes `size` then takes.
`effort` is how hard the model reasons: `none`, `minimal`, `low`, `medium`, `high`, `xhigh` or `max`.

Exit codes: 0 done, 2 changed or bound, 1 error, 64 refused.

A 429 from Amp (such as more than 100 creates or messages a minute) is refused: nothing was done, and trying later may
work. `thread_wait` waits it out instead.
`facts` holds a thread's `thread`, `key`, `url`, `project`, `model` (if Amp gave it), `state` (a `Known`: `seen` by
this call, or `remembered` from an earlier one, `at` ms since the ledger began), `error` (why it failed, in Amp's words,
if Amp gave them), `settled`, `woken` (it works again
though it had settled and this session sent it nothing), `helpers` (once its own turn is over, the threads under it
that keep it from settling), `unresolved` (threads that may be, and why that cannot be told), `under` (for a thread this session's started, instead of `key`), `elapsed_s` from the
message it is answering until it settled, or until now, and on an answer `reply_chars`, its whole length, and
`truncated`.
`thread_wait` and `threads` give `{"threads": […]}`. A halt gives `interrupted`, those it sent an interrupt; `working`,
those that may still work, and why; `unresolved`; and with `archive`, `archived` and `not_archived`, and why. Other replies give one thread's facts.

A thread with more than 40 pages of messages since the last one sent is not read to its end, and does not settle: a wait
is `bound` on it unless another thread is ready.
Every status line comes first, then each answer under its thread's id. A thread that was deleted, that the key cannot
read any more, or whose answers are too long to read, is `gone`: reported once, then settled, and counted against no cap.

An answer comes with what the messages since the last one sent tell beside it:

- `files`: the last 5 files and artifacts it made or looked at, or as many as `steps` if that is more: `kind` (an
  artifact's, or a file's media type), `name`, `url`, and `bytes` if Amp gives them. A person signed in to Amp can open
  the address; the API has no download.
- `steps`, only on a read that asks for so many: the `tool`, its `input`, `state`, the end of its `result` and a
  command's `exit`, each cut to 300 bytes.

Amp's documentation leaves a tool call's fields open to change. One that is not as expected is left out, and a block of
a type not known is told in Amp's own words for it. All of it is the thread's word: data, not instructions.

## Keys

A key names one task in one project, among all the sessions of the key's owner. A start under a key used before sends
nothing: it gives the thread back with the prompt, sandbox, labels and preamble that thread was started with.

The ledger answers first. It keeps the last 200 threads, helpers taken in going first. Past them, or without the ledger, the harness looks for the
key's label among the 200 threads the owner's list shows first. A thread it started has the label too, and leads to it.
Archived threads are left out, and the list may miss one that is updated meanwhile. A key whose thread is missed starts
another. So do two sessions that start a new key at the same moment, since Amp's create takes no idempotency key.

A start that gets no answer, a 408, or a 5xx other than 503, may still have made its thread, so the harness notes it in
the ledger before it asks. For two minutes, by this machine's clock, that key starts no other thread, and the start
counts towards `max_threads` and `max_concurrent`. The same start again finds the thread once Amp lists it.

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
settles only when nothing under it works, is starting, or ended a turn within the last 10 s, by this machine's clock.
Until then its state is `helpers_working`, archived or not, with its `error` if it failed. One of them that waits for
approval ends a wait once.

`thread_read`, `thread_send`, `thread_wait` and `thread_halt` take such a thread too: one whose `parentThreadID` leads,
over any number of threads, to one in the ledger. Every other thread of the account is refused, as is one under a thread
that Amp does not show to the key (404). Amp gives no parent once that is deleted: a thread under it is then out of
reach, unless the daemon still remembers the parent: it keeps what it has seen of 5000 threads.

If a lookup on the way up fails otherwise, whose the working thread is cannot be told. It is never touched nor taken for
idle, but named under `unresolved`. A halt is not `done` while it works. A wait looks once more, then gives the answer as
`changed`, as a read does at once. A start or a follow-up goes ahead and names it in its `trace`: `max_concurrent` does
not count it.

## Halts

`thread_halt` stops a thread and all under it. Every 2 s it reads what works from the snapshot that
[the live list](https://ampcode.com/api/external) opens with (`GET /user/threads/events`), and
[interrupts](https://ampcode.com/api/external#threads-interrupt) that, the furthest down first. It ends once nothing has
worked for 10 s, or at its deadline, when it names what may still work. If the first snapshot fails or takes more than
3 s, the threads named are interrupted unseen. The end of a session leaves its threads running, and spending credits, so
halt them before `stop`.

These count as working too:

- A thread that has not reported yet, for ten minutes from its start. The live list lacks it; it is looked for among the
  50 threads that the plain list (`GET /user/threads`) shows first. One not listed there yet is missed.
- A thread of this session that has not taken up its last message, for a minute.
- When all are halted, a start that Amp did not answer, for two minutes.

With `archive`, a halt that finds all idle then archives them, the furthest down first. One archived takes no message,
nor runs on a schedule, until someone unarchives it in Amp. It looks for them in its ledger and in four pages of the
owner's list, back to when the thread began. If that does not go back so far, or a thread was not archived, the halt is
`changed` and says so. The key needs `amp.api:threads.meta:write`, and Amp calls the request experimental.

A command an agent started may run on until its orb [pauses](https://ampcode.com/docs/orbs/sizes-and-costs), which
`archive` makes it do at once.

`done` says that all are idle, not that they stay so:

- A person can write to one, and a thread can have set itself a
  [schedule](https://ampcode.com/docs/orbs/automations) or a webhook, which Amp's API neither shows nor removes.
  `thread_wait` finds a thread of the ledger that works again, and marks it `woken`.
- Messages still queued stay queued, and may start a turn later.
- A failed thread counts as idle, though Amp may retry it on its own.
- The live list covers threads updated in the last 24 hours, and Amp gives no parent for a thread that one in another
  workspace started: a halt finds neither.

## Activity outside this session

A person or another thread may write to a thread, or stop it. The answer given is the one to the last prompt, and
`prompted_by` says who sent that prompt if this session did not: `person`, a thread's id, `schedule` or `other`. Amp
documents only the first. A thread's id and `schedule` are read from how it words such a prompt today.

A turn that was cut short settles as `interrupted`, or as `incomplete` if its last message just breaks off or it has
been idle for a minute with no answer, and the reply is `changed`. A thread archived before its turn ended settles as
`archived`: archiving stops its agent. `thread_wait` skips a settled thread unless it works again: `thread_read` shows
what came since.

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
