# mind-harness

mensor minds behind the [harness contract](../kit/HARNESS.md), through a host's HTTP API (`/v1/minds`). A mind is a
model with hands that works through prompts; this harness gives one a prompt and waits for the turn it starts to end,
reads what it said and did, and can interrupt it.

It never makes, ends or configures a mind: that stays with whoever runs the host. Each prompt goes under a key of its
own, so the one request sent again after a lost answer is stored once, and two callers' prompts are never taken for
one.

```sh
export MIND_TOKEN=…                                  # the host's token, or one `mensor token --mind NAME` made
P='{"url": "http://127.0.0.1:7878", "default_mind": "main"}'
mind-harness --policy "$P" minds                    # the minds the token reaches, with state, hands and length
mind-harness --policy "$P" ask 'Sum up what changed in docs/ today'   # gives it and waits, 90 s at most
mind-harness --policy "$P" wait                     # waits on, after a bound
mind-harness --policy "$P" read --limit 10          # its newest items, one line each
mind-harness --policy "$P" interrupt                # stop its turn
mind-harness stop
```

`MIND_TOKEN` goes to `curl` on its standard input, not in its arguments. A host without a token needs none. A
session serves one call at a time: a wait holds its session until it ends.

## Commands

| Command | Input | Stops with |
|---|---|---|
| `minds` | | done: each mind the token reaches |
| `ask` | `text` (operand), `mind`, `timeout_ms` (90000, at most 600000; 0 gives the prompt and does not wait), `chars` (4000) | as `wait`, for the turn the prompt starts; done at once with `timeout_ms` 0 |
| `wait` | `mind`, `timeout_ms`, `chars` | done when the turn rests; changed when it paused or could not ask its model, or the mind came to wait for a hand; ended when the mind has; bound at `timeout_ms`, with how far it got |
| `read` | `mind`, `from`, `limit` (20, at most 512), `chars` | done: its items from `from`, or its newest, as many whole as `chars` holds, and `next` |
| `interrupt` | `mind` | done: its state after, or that it had no turn to stop |
| `stop` | | done: the daemon ends; the minds carry on |

`mind` may be left out when the policy names a `default_mind`. Exit codes: 0 done, 2 changed or bound, 3 ended,
1 error, 64 refused (a token that is wrong or does not reach the mind, no such mind, one that has ended).

`wait` follows the turn of the last prompt this daemon gave the mind, or else of the last prompt in its history. A
turn ends where the mind rests after its prompt: a step that asks for no tool, with no prompt after what it saw; or a
pause, or a failure of a request that saw the prompt. It shows the turn's last words whole and the earlier ones cut,
and nothing after another prompt comes into the turn: `read` gives the rest. A wait that runs out says how far the
turn got, and shows only the words an earlier wait did not. A mind already waiting for a hand is waited on, as the
hand may come.

A mind's words follow its name at the end of the view. `facts` holds the mind's status as `mind` (`name`, `state` as
a `Known`, `hands`, `waiting`, `length`), or every mind's as `minds`; `ask` adds its `key` and `stored`; `ask` and
`wait` add the `prompt`'s index, the `items` after it, `said_chars` and `truncated`; `read` adds `from`, `next` and
`truncated`.

## Policy

| Field | |
|---|---|
| `url` | The host, `http` or `https`. `http://127.0.0.1:7878` if not given. |
| `default_mind` | The mind a command acts on when it names none. |

## Hosts

Verified against `mensor serve`. A host that makes a mind on its first prompt, as `crates/cloudflare` does, answers 404
for it before: `ask` reads its turn from the start of its history.

## Build and verify

```sh
make build-harnesses                         # target/harness/mind-harness, built with --profile harness
cargo test -p mind-harness                   # against a fake host, and the conformance check
make test-mind                               # against a real `mensor serve`, built from crates/mensor
```

It needs `curl`.
