# amp-harness

[Amp](https://ampcode.com) threads behind the [harness contract](../kit/HARNESS.md).
A thread is an Amp agent working on its own in an orb, Amp's cloud sandbox, on one project, through Amp's
[Threads HTTP API](https://ampcode.com/api/external#threads-create) (`/api/v2`, December 2026), as the owner of
`AMP_API_KEY`, which must be a personal access token: the API refuses the CLI's own sign-in with 401.

The harness starts threads, sends them follow-ups, waits for them to settle and reads their answers. It keeps a ledger
of what it started, so the same `key` never starts a second thread, not even after a restart.

It drives orbs only. To run Amp on this machine, drive the `amp` CLI interactively with
[tty-harness](../tty): its execute mode (`amp -x`) stalls part way through most turns.

```sh
export AMP_API_KEY=…   # a personal access token: amp.api:threads:write, threads.meta:read, threads.contents:read
P='{"sandbox": "isolated", "labels": ["harness"], "preamble": "Do not push or open pull requests.\n\nThe task:\n\n"}'
amp-harness --policy "$P" thread_start --project acme/web --key flaky-test 'Find why test_x is flaky and fix it'
amp-harness --policy "$P" thread_wait                # until a thread settles, with its answer; 120 s at most
amp-harness --policy "$P" thread_send --thread T-… 'Now add a regression test'
amp-harness --policy "$P" thread_send --queue --thread T-… 'When finished, summarize your changes'
amp-harness --policy "$P" thread_read T-…            # its state and last answer
amp-harness --policy "$P" thread_halt T-…            # interrupt the running turn
amp-harness --policy "$P" thread_halt --recursive T-… # include verified child orbs
amp-harness --policy "$P" thread_halt --recursive --until-idle T-… # watch for restarts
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
| `thread_start` | `prompt` (operand), `project`, `key`, `size`, `model`, `title` | done: the thread, `starting`; refused (the key used before in another project; the day's or the concurrent count reached; no `AMP_API_KEY`); error (Amp's: 400, 401, 402 out of credits, 403, 404, 5xx) |
| `thread_send` | `thread`, `text` (operand), `queue` | done; refused (not a thread of this session; a settled thread while the concurrent count is reached; 409, the thread archived) |
| `thread_wait` | `threads`, `timeout_ms` (120000, at most 600000), `chars` (4000) | done as soon as one settles idle, with its answer; changed when one is interrupted, ends incomplete, fails, waits for approval or is gone (404, 403, 410, or too long to read); bound (none in time) |
| `thread_read` | `thread` (operand), `chars`, `timeout_ms` (60000) | done: its state and last answer, or its words so far; changed (interrupted, incomplete or gone); bound (Amp did not answer in time) |
| `thread_halt` | `thread` (operand), `recursive`, `until-idle` | by default, done when Amp accepts the interrupt request, refused for an already settled turn. For a recursive stop see below. |
| `threads` | | done: the ledger, with no request to Amp |
| `stop` | | done: the daemon ends; the threads keep running |

Exit codes: 0 done, 2 changed or bound, 1 error, 64 refused.

A 429 from Amp (more than 100 creates or messages a minute) is refused: nothing was done, and trying later may work.
`facts` holds a thread's `thread`, `key`, `url`, `project`, `model` and `agentMode` (once Amp gives them), `state` (a
`Known`: `seen` by this call, or `remembered` from an earlier one, `at` ms since the ledger began), `settled`,
`elapsed_s` since the message it is answering, and on an answer `reply_chars`, its whole length, and `truncated`.
`thread_wait`, `threads` and `thread_halt` with either flag give `{"threads": […]}`, the others one thread's facts.

A message history still incomplete after 40 pages leaves the turn unsettled. A wait still returns
other ready threads and names the limited thread in its trace. Otherwise the page limit returns `bound`.
Every status line comes first, then each answer under its thread's id. A thread Amp no longer has, or answers too
long to read, is `gone`: reported once, then settled, and counted against no cap.

## Follow-ups and interrupts

`thread_send` now steers by default. If the agent is working, Amp delivers the message into its current
turn at the next opportunity. Use `--queue` to deliver it after that turn. Both start a turn when idle.
On an ambiguous send, repeat the same text and mode. Amp deduplicates by message ID even if the mode changes.
A queued prompt can arrive after a later steering message. The harness checks their IDs in send order
during recovery and reads answers in delivery order. Recovery can only account for prompts visible in history.
The old `--steer` flag is gone. Run `amp-harness stop` on an existing daemon before using the new binary.

By default, `thread_halt` sends [one interrupt](https://ampcode.com/api/external#threads-interrupt) to the
named thread. Amp can accept it even if the turn just finished. Queued messages and child orbs are unaffected.

`--recursive` includes verified descendant orbs. The root must belong to the session and is interrupted
first, even when idle. The harness follows successful `create_thread` results with an `orb` executor and
verifies each direct `parentThreadID` with Amp before reading or interrupting a child. It walks through idle
parents. Inline subagents have no independent thread to interrupt. Without `--until-idle`, the harness
repeats discovery once, checks final states and sends at most one interrupt per thread.

`--until-idle` watches the root for resumed work. Combine it with `--recursive` to keep discovering and
watching descendants too. **This can interrupt manual work started from the Amp website during the watch.**
The harness pauses two seconds between probes. A fresh working report, a return to activity or a new
prompt on a busy thread can trigger another interrupt. A message newer than idle or error metadata counts
as pending. An unchanged working report never triggers a repeat. A lost interrupt response ends the watch
with an unconfirmed result. The harness never retries that request.

A sustained stop needs at least ten seconds between complete inactive observations. A change in the
transcript, state report or discovered threads restarts that interval. Inactivity includes a stopped turn
that ended in error. The check is sampled. Amp can still run queued work or retry a failure later.
The API has no queue-clearing operation. On the [Amp website](https://ampcode.com/docs/prompting), use the
Queued badge to delete a pending message.

With either flag, `facts.threads` lists each candidate, parent, interrupt attempt count, latest outcome,
last observed state and any issue. The reply is `done` on confirmation, `changed` for an unresolved
stop or `bound` at a limit. The whole command has 60 seconds, including the final ledger refresh.
Discovery allows 32 threads including the root, four concurrent visits and 40 pages per scan per thread.
A visit has eight seconds for discovery. Only links recorded in Amp's structured history can be followed.
The command never drains queues or adds descendants to the ledger.

## Activity outside this session

An idle thread whose latest tool result records cancellation is `interrupted`. An idle report following
unfinished streaming text is `incomplete`. Both count as settled and return `changed`. This also works when
someone stops the turn in Amp. Without evidence of how the turn ended, a wait can still reach its time limit.

`threads` only reads the ledger. `thread_wait` skips threads already marked settled. After someone writes in
Amp, `thread_read` refreshes a settled thread. A read or a completed wait that sees a later user prompt sets
`external_prompt` to true and shows only the answer since that prompt. Elapsed time still starts at the last
message sent through this session. No child orb is added to this ledger by delegation.

## Policy

| Field | Means |
|---|---|
| `sandbox` | The orb sandbox profile every thread runs in (`orbSandbox`), such as `isolated`. |
| `labels` | Labels every thread carries, besides its key's. |
| `preamble` | Text put before every thread's first message, such as what it must not do. Without it, nothing. |
| `max_threads` | The most threads started in one UTC day. Without it, no limit. |
| `max_concurrent` | The most threads not yet settled at once, a follow-up to a settled thread included. Without it, no limit. |
| `api` | The API's base URL, for a workspace with its own domain (`https://ampcode.com/api/v2`). A thread found again gets its URL on this host. |

The counts are of this session's ledger, not of the account: another session, or Amp's own app, starts threads the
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
  cursor of the page holding that message. Past 200 threads, the oldest settled ones go. A start under a key in the
  ledger gives that thread back without asking Amp. A key not in it is looked for among the owner's newest 200
  threads by its label first, and so is a thread whose create failed unanswered or with a 5xx, so a thread whose
  start was lost is found again, not started twice: the create endpoint has no idempotency key. A thread found again
  is read for the follow-ups the harness sent it, which its message ids give.
- **Follow-ups** go under a `messageID` made from the thread, the number of follow-ups it has taken and the text. A
  retry after a lost acknowledgement uses the same ID. Once the send is acknowledged, another call with
  the same text gets a new ID.
- **Settling.** Amp reports a thread's state up to about ten seconds late, and the old state stays until then: a
  thread idle before a follow-up still reads `idle` after it. A complete answer needs a final assistant message after
  the latest prompt. The harness recognizes `awaiting_approval` and `error` only when reported after the
  message was sent (with 2 s for local clock skew). A newer message timestamp from Amp takes precedence. An approval
  stops a wait once and gives the approval URL, even while a follow-up is still queued. The last words or
  tool call are included when visible. `thread_wait` looks every 2 s for 20 s, then every 5 s,
  and rides out three rounds in a row that Amp does not answer, backing off.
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
about fifteen seconds. Dependencies are harness-kit, serde and serde_json; HTTPS is `curl`'s.
