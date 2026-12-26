# mind-harness

mensor minds behind the [harness contract](../kit/HARNESS.md), through a host's HTTP API (`/v1/minds`). A mind is a
model with hands that works through prompts; this harness gives one a prompt and waits for the turn it starts to end,
reads what it said and did, and can interrupt it.

It never makes, ends or configures a mind: that stays with whoever runs the host. A mind's name is checked as mensor
checks one before it goes into a request. Each prompt goes under a key of its own, so the one request sent again after
a lost answer is stored once, and two callers' prompts are never taken for one.

```sh
export MIND_TOKEN=…                                  # one `mensor token --mind NAME` made, for that mind alone
P='{"url": "http://127.0.0.1:7878", "default_mind": "main"}'
mind-harness --policy "$P" minds                    # the minds the token reaches, with state, hands and length
mind-harness --policy "$P" mind_ask --timeout_ms 300000 'Sum up docs/'      # gives it and waits; options go first
mind-harness --policy "$P" mind_wait                # waits on, after a bound
mind-harness --policy "$P" mind_read --limit 10     # its newest items
mind-harness --policy "$P" mind_interrupt           # stop its turn
mind-harness stop
```

A mind drives another through a hand that runs this harness. The hand runs it with a cleared environment, so the
token is passed by name. Whoever runs the host asked makes it there, with `mensor token --mind main`, and keeps the
name that tells, to revoke it by: the host's log has only the names of tokens hands dial with. Give the hand no other
capability, and the mind no shell on another hand that runs as the same user: either could read the token, which
can also end the mind asked.

```sh
MIND_TOKEN=… mensor hand --mind boss --hand minds \
  --capabilities '' --harness mind=/usr/local/bin/mind-harness \
  --harness-policy mind='{"url": "https://far.example.com", "default_mind": "main"}' \
  --harness-env mind=MIND_TOKEN
```

`MIND_TOKEN` goes to `curl` on its standard input, not in its arguments. A host without a token needs none. A
session keeps the one it started with: to give another, start its hand again, or without a hand, `stop` it. It
serves one call at a time. A wait ends within 2 s once its caller has gone, and the next one gives the answer; it
ends for a `stop` too.

## Commands

| Command | Input | Stops with |
|---|---|---|
| `minds` | | done: each mind the token reaches |
| `mind_ask` | `text` (operand), `mind`, `timeout_ms` (90000, at least 1000 and at most 600000; 0 gives the prompt and does not wait), `chars` (4000) | as `mind_wait`, for the turn the prompt starts; done at once with `timeout_ms` 0; ended, with no prompt given, when the mind has; giving the prompt may take 30 s, whatever the time given |
| `mind_wait` | `mind`, `timeout_ms` (90000, at least 1000), `chars` | done when the turn rests; changed when it paused, could not ask its model, rested with another caller's prompt in it, or the mind came to wait for a hand; ended when the mind has; bound at `timeout_ms`, with how far it got |
| `mind_read` | `mind`, `from`, `limit` (20, at most 512), `chars` | done: its items from `from`, or its newest, as many whole as `chars` holds, or the first cut, and `next` |
| `mind_interrupt` | `mind` | done: its state after; ended when the mind has |
| `stop` | | done: the daemon ends; the minds carry on |

`mind` may be left out when the policy names a `default_mind`. Exit codes: 0 done, 2 changed or bound, 3 ended,
1 error, 64 refused (a name that is not a mind's, no token where the host wants one, a token the host refuses or that does
not reach the mind, no such mind, a prompt refused with 409, as when the mind ended first).

A prompt is refused only when the mind does not have it. When no answer said whether it does, the error says that it
may: `mind_wait` then gives the prompt again under the same key, which the host stores once however late a first try
arrives, and waits for the answer. The same words asked again do the same, and other
words are given after it. When the mind has the prompt and
the host fails after, the error says so.

`mind_wait` follows the turn of the last prompt this session gave the mind, or else of the last prompt in its
history, or of a return from the background that woke it since. Once this session was given that prompt's answer, a
wait goes on to what a return from the background or a message from the mind's parent or child has it say since, and
waits for it while a call runs there. A turn ends where the mind rests after its prompt: a
step that asks for no tool, with no prompt or return that is not quiet after what it saw; or a pause, or a failure
of a request that saw every prompt so far, unless the mind waits it out and asks again by itself (`retryMs`). A message from
the mind's parent or child is no other caller's: the turn goes on past it. A prompt from another caller that comes
into the turn, or just before it and not yet answered, may be covered by the same answer, and the wait says so. It
shows the words of the steps that saw the prompt: the last whole and the earlier cut. A wait that runs out says how far
the turn got. A mind already waiting for a hand is waited on, as the hand may come.

A wait blocks on the mind's history as it is stored (`/events`), and reads the mind's state again after 2 s without
an item, as a hand that leaves is in no item, and once the turn ends. A host that does not answer is asked again while
time is left, and a history that breaks off is followed again from where it stopped. When the host is still away at the
end, the wait says since when, and gives what it had read. The look once the turn ends may take 2 s past the time given.

A mind's words follow its name at the end of a wait's view. `facts` holds the mind's status as `mind` (`name`,
`state` as a `Known`, seen when the host said it, `hands`, `waiting`, `length`), or every mind's as `minds`;
`mind_ask` and `mind_wait` add the `prompt`'s index; `mind_read` adds `from`, `next` and `truncated`.

## Policy

| Field | |
|---|---|
| `url` | The host. `http://127.0.0.1:7878` if not given. |
| `default_mind` | The mind a command acts on when it names none. |

## Hosts

Verified against `mensor serve`. A host that makes a mind on its first prompt, as `crates/cloudflare` does, answers 404
for it before: `mind_ask` reads its turn from the start of its history. `crates/cloudflare` lists no minds: `minds`
fails there with its 501. It takes only the host's own token, not one `mensor token` made.

## Build and verify

```sh
make build-harnesses                         # target/harness/mind-harness, built with --profile harness
cargo test -p mind-harness                   # against a fake host, and the conformance check
make test-mind                               # against a real `mensor serve`, built from crates/mensor
```

It needs `curl`.
