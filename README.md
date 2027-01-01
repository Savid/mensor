# mensor

An AI agent split in two. The **mind** holds the history and calls the
model; a host (`mensor serve`) runs minds and serves their HTTP API. A
**hand** does the work: it connects to its mind, says what it can do, and
runs the calls the mind sends it. One mind drives several hands at once.

- **Keys away from commands.** Run the host apart from its hands, and the
  model's key and the history stay off the machines where commands run.
- **No call runs twice.** Calls are stored before they are sent, and
  survive dropped connections and restarts. One that may have run is
  reported as unknown, never sent again.
- **Child minds run in parallel**, each with its own copy of the
  workspace: a fork with the history so far, a spawn with only its prompt.
- **A hand in any language**, over a small JSON protocol.

![You prompt a mind over HTTP. The mind holds the history and calls the model. Its hand tools are whatever its hands say they can do, and run on those hands, which dial in from where they run. Of its own tools, tell and wait reach its parent or children and end ends a child, needing no hand, fork, spawn and clone_hand have a hand clone itself, and release_hand releases one.](docs/images/overview.svg)

## Quick start

From source, with Rust 1.97 (pinned in `rust-toolchain.toml`), or a
[release](#install)'s `mensor` in place of `cargo run -p mensor --`. `run`
hosts the mind `main` and its one hand, `local`, in one process:

```bash
export ANTHROPIC_API_KEY="$(cat path/to/anthropic.key)"
mkdir -p build /tmp/demo
cargo run -p mensor -- run --dir /tmp/demo --store build/mensor.sqlite
```

```bash
api=127.0.0.1:7878/v1/minds
curl -s -X POST $api/main/prompt -H 'content-type: application/json' \
  -d '{"text":"Write a haiku to haiku.txt. Then fork: one child translates it into French, one into German. Wait for both and pick one."}'
curl -sN $api/main/events   # the history as it grows, and each reply as it streams
curl -s $api                # main and its children
```

`run`'s commands run as you, beside the model's key: use it only on a
machine you trust the model with. A hand is no sandbox; see
[docs/security.md](docs/security.md).

## Split the mind from its hands

Run the host and each hand on their own, here or on other machines, or in
containers as [examples/docker](examples/docker) does. The first hand to
name a mind starts it:

```bash
mkdir -p build /tmp/a1 /tmp/b2
cargo run -p mensor -- serve --store build/mensor.sqlite
cargo run -p mensor -- hand --mind m --hand a1 --dir /tmp/a1   # another shell
cargo run -p mensor -- hand --mind m --hand b2 --dir /tmp/b2   # and another
```

```bash
api=127.0.0.1:7878/v1/minds
curl -s -X POST $api/m/prompt -H 'content-type: application/json' \
  -d '{"text":"Write a haiku in a1 and a limerick in b2."}'
curl -sN $api/m/events
```

## Hands

| Hand | Runs | Reaches its mind by | Can do |
| --- | --- | --- | --- |
| `mensor hand` | in its own process, anywhere | WebSocket | `commands`, `files`, `clone`, harnesses |
| `local` of `mensor run` | in the host | memory | `commands`, `files`, `clone` |
| `local` on Cloudflare | in the mind's Durable Object | memory | `files`, `fetch` |
| your own program | anywhere | WebSocket, speaking [the protocol](docs/protocol.md) | what it declares |

| Capability | Tools | Does |
| --- | --- | --- |
| `commands` | `bash` | A command: 10 minutes unless `timeoutMs` says, 64 KiB of output a stream. |
| `files` | `read`, `write`, `edit`, `list` | A relative path starts at `--dir`; nothing confines it. `read` returns at most 256 KiB, of a file of at most 64 MiB. |
| `fetch` | `fetch` | An HTTP request. Cloudflare only. |
| `clone` | | Copies the hand, for `fork`, `spawn` and `clone_hand`. |
| a harness, `--harness NAME=PATH` | its commands | Drives one environment through a program that keeps [harness-kit](harnesses/kit/HARNESS.md)'s contract: a terminal, a phone's screen, a browser. |

- Every hand tool takes `hand`, optional while only one of the mind's hands
  can do that tool. Calls to different hands run at once; calls to one hand,
  in order.
- On macOS, `commands` and harnesses need 14.2 or later and a login at the
  Mac's screen: see [Install](#install).
- A new capability is a `mensor_hand::Capability`. A hand in another
  language speaks the protocol, as [examples/own-hand](examples/own-hand)
  and [examples/opencode](examples/opencode) do.
- A harness is a program, not a library: `PATH schema` lists its commands,
  and each becomes an operation of the capability `NAME` with the command's
  input schema. One marked `"offered": false` does not: it is for
  [a program that has the hand built in](#a-hand-in-your-own-program). No command takes a field named `hand`, which the mind gives
  each tool itself: the hand refuses one that does. A call runs `PATH --dir
  D --json request '<input>'`, whose daemon keeps the environment between
  calls, and its reply comes back with its images. Every run of it is in
  `--dir`, with `PATH`, `HOME`, the locale and a few more of the hand's
  variables (Android's own on Android), and those `--harness-env NAME=VAR`
  names. Give a key, such as amp-harness's `--harness-env amp=AMP_API_KEY`,
  to a hand with `--capabilities ''`, so that no shell beside it can read
  it.
- `--harness-policy NAME=JSON|@FILE` sets what the harness may do, such as
  a deny list. It is passed as `--policy` every time: the daemon starts
  under it and keeps it. A harness that declares no policy is refused one.
- The session lives in `--harness-dir NAME=DIR`, or by default in a
  private folder outside the hand's directory,
  `<clones>/.state/<ID>/NAME`, mode 0700, one per hand and per clone; a
  clone's ID is its copy's, `<mind>~<hand>.<code>`. A hand owns a session
  of its own once it sends a request through it, and leaves an idle one
  alone, since `--harness-dir` may point it at another's. A clone's state
  is made for it alone, so it owns its sessions from the start. A hand
  ends the sessions it owns as it ends, and a clone's before its copy is
  removed, with `PATH --dir D stop --timeout 5000`: harness-kit ends the
  daemon, and the hand trusts its exit code, never signalling it itself.
  Mensor never deletes what it could not stop, and never forgets a
  leftover until it is gone. A clone's copy and state are kept, the state
  marked `.left-over`, when a stop fails, or when the state holds a session
  of a harness the hand is no longer given (re-add that `--harness`, or
  stop and remove the folder by hand), or when either cannot be removed. The
  copy is removed first and the state, with its marker, last. No hand is
  started on a marked copy. The next start finds such states in its own
  clones folder, stops them again, and removes them only once stop exits
  0. A copy with no state folder ran no harness, and starts again as usual.
- A harness's `schema` says whether two sessions act on the same thing,
  such as one screen: `"sessions": "shared"`, which a harness that does not
  say is taken to be. A hand with a shared harness has no `clone`, so its
  mind gets no `fork`, `spawn` or `clone_hand` for it, unless
  `--harness-share NAME` lets it.

  ```bash
  mensor hand --mind m --hand phone --capabilities '' \
    --harness android=/usr/local/bin/android-harness \
    --harness-policy android='{"deny": ["com.example.bank"]}'
  ```
- When actions repeat without visible progress, the mind records why it
  stopped and asks for one final answer. It runs no calls from that answer.
  It checks cycles of up to four calls, identical views and results across
  targets or operations, and repeated errors between unchanged views on the
  same hand and capability. Harness traces, observation times and renewed
  screenshot ids do not count as progress. Waits must repeat their arguments,
  so increasing a timeout can continue. A new prompt starts a new attempt.
- A result can include [images](docs/protocol.md#images). In
  [examples/image-hand](examples/image-hand) a hand draws a card and the
  model reads its colours.

![When something fails. A connection drops: the hand holds the result, and the mind gets it when the hand reconnects. A hand restarts mid-call: the call's outcome is unknown, and the model is told to check. A hand is away: the call waits, and is sent when the hand is back, unless a prompt comes first: then it does not run. A hand dies: release it, its call is unknown, and the turn goes on. An interrupt: a running call is cancelled, and one not yet sent does not run. The host stops mid-fork: the children are made first, so the fork completes once.](docs/images/failures.svg)

The mind asks its model only while a hand is connected, or once it has
released every hand: release a dead one with `POST /v1/minds/{m}/release`.
Its name is then used up for good: start its replacement under another.

A prompt that comes mid-turn steers it. The model's answer in progress is
dropped, and nobody is told more of it, and the model is asked again at
once with the prompt in view. What has started runs on: a call on a hand,
and a `tell` or an `end` on its way. A `wait` ends at once with what it
has heard. Nothing else of the step runs: not its later tool uses, nor a
call waiting for a hand that is away, nor one a hand was sent and never
read, once that is known: a hand reads a call already on its way and runs
it. A summary being written is not dropped: the prompt follows it, and is
answered even if the summary fails. A message from the parent or a child
only ends a `wait`: it joins the next request. Only an interrupt, or the
model's `cancel` of a call in the background, cancels what runs.

### A hand in your own program

A Rust program can hold a hand itself, with `mensor-hand-host`, and do on it
what no mind may ask for:

- `Harness::call_kept` runs a harness's command marked `"offered": false`,
  and passes its input, which may be a secret, on standard input.
  browser-harness has two, with the policy `secrets`, for a login whose
  password the mind never sees. `field` tells what site and field it would
  go to. If the program agrees, `fill` fills it in and presses Enter.
  [Its README](harnesses/browser/README.md#a-secret) says what the program
  must check.
- `Commands::end` kills what the hand's commands left running, waits until
  it is gone and returns an error if something stays. Dropping the last copy
  of the `Commands` kills it too, but can at most log what stays.

## The mind's own tools

| Tool | Does |
| --- | --- |
| `fork` | Takes 1 to 8 prompts. Clones a hand per prompt, and starts a child mind on each copy with the history so far and its prompt: copies of the mind that carry on as it would. |
| `spawn` | Takes what `fork` does. Starts each child with only its prompt and a note naming its parent: a mind with a role or task of its own, which the parent's history would only lead to take on the parent's. It draws on the same `--max-forks` budget. |
| `wait` | Waits up to `seconds` (600, at most 3600) for children to end their turns, or until one of them or the parent sends a message, and returns what each said or is doing. A mind is not told when its children finish. |
| `tell` | Prompts the parent or a child, marked "(From m:)". It joins that mind's next request, and ends a `wait` it is in, but steers nothing else. |
| `end` | Ends one of the mind's own children, as `{"mind"}`, and every mind that child forked or spawned, as `POST /v1/minds/{m}/end` does. One whose child has ended already says it ended. An `end` of the mind itself, its parent or any other mind does not run. |
| `clone_hand` | Clones a hand into the same mind, as another hand. |
| `release_hand` | Releases a hand. A clone's copy is deleted. |
| `background` | Runs one of a hand's tools without waiting for it, as `{"tool", "input", "hand"}`: the turn goes on, or ends. When the call returns, the mind is told how, as a prompt is told, and wakes if it was at rest. Offered only when `--mind-tools` names it. |
| `cancel` | Stops a call `background` runs, as `{"call"}`, and frees its hand from the model's next step on. Offered with `background`. |

![fork branches the history into a child mind per prompt, each with a hand on a copy of the directory. clone_hand gives the same mind a second hand on a copy, until release_hand releases it and deletes the copy.](docs/images/fork.svg)

![A parent forks two children, waits without a hand while they work, hears what each said, tells one to add a title, and waits for that one alone.](docs/images/talk.svg)

- They are offered while they apply: `fork`, `spawn`, `clone_hand` and
  `release_hand` while a hand can clone, `tell` and `wait` while a hand can
  clone or the mind has a parent or children, `end` while a hand can clone
  or the mind has children, and `background` and `cancel` while a hand has
  a tool.
- On a host that offers several models (`--models`), `fork` and `spawn`
  show them, and take each of `prompts` as `{"prompt", "model"?, "effort"?}`:
  easy work for a cheap model, or one task on several. A child given no model
  keeps its parent's and its effort; one given a model works at the
  effort given with it, or else the host's for that model, and
  `switched` in its status says which. A model or effort not offered, or an
  effort without a model, is refused before anything is cloned, and so is a
  key `fork` and `spawn` do not take, such as a `model` beside `prompts`. A
  forked child on another model rereads the whole history at full price,
  without its parent's reasoning; a spawned one starts empty. With one
  model, the tools say nothing of models.
- A call in the background is for one that waits for something to happen,
  such as a harness's `wait` for text on a screen: the mind spends nothing
  until it returns. Its hand runs nothing else until then. A mind with one
  hand, as `mensor run` makes, uses no hand tool until the call returns;
  to watch a command or a file while it works, give it a second hand on
  the same directory, as
  `mensor hand --mind m --hand w1 --dir <dir> --clones <dir>.w1`. Each hand
  needs a `--clones` of its own, which also keeps its harnesses' screens its
  own.
- A prompt leaves a call in the background running; `cancel` stops one,
  and an interrupt, a release or the mind's end stops them all, without
  waking it. A cancelled harness call stops its client, not its daemon,
  which finishes what it was doing before it serves the hand's next
  request. A call ends when its hand says so: a harness's own timeout is
  its deadline.
- The model is told how a call in the background ended as a note that
  says it is not the owner's, with its result quoted. The returns told
  together after a step share what one step's results may hold, and their
  images are noted, not shown.
- After each prompt of the owner's, `--max-wakes` returns may wake a mind
  at rest; one that joins a busy turn wakes nothing and spends none. A
  summary keeps the count, and a fork's or spawn's child, or a mind made
  from another's history, starts afresh. Later returns are stored, shown as
  `held` in its status, and told at the owner's next prompt: a message
  from a parent or a child renews nothing. A paused or failed mind wakes
  for no return until it is prompted. A visual stop uses the remaining
  wake budget. Returns arriving during or after the final answer are
  held for the owner's next prompt.
- A child is `<root>.<code>`, such as `m.d3342iuj`, where the root is the
  mind it descends from, and has its parent's settings but for a model it
  was given. A waiting parent needs no hand, and survives a host restart.

## Configuration

| `serve` and `run` | Default | |
| --- | --- | --- |
| `--listen` | `127.0.0.1:7878` | Anything else needs `MENSOR_TOKEN`. Plain HTTP: put TLS in front off loopback. Port `0` takes a free one, which the log names (`serving hands and the API listen=…`). |
| `--store` | memory | A SQLite file, which one host holds at a time. `MENSOR_POSTGRES` names a Postgres database instead: [docs/postgres.md](docs/postgres.md). |
| `--model` | `claude-opus-5-5` | The model. A `messages:`, `chat:` or `responses:` prefix names its API; without one, Messages if a Claude key is set, else Chat. `--models a,responses:b` adds others a mind may be made with, or a [child](#the-minds-own-tools) given, on any API. |
| `--effort` | the model's | For `--model` and the models behind its API: `low`, `medium`, `high`, `xhigh` or `max` for Claude. |
| `--system-file` | none | The system prompt. |
| `--max-tokens` | `16000` | Caps one Messages reply, reasoning included: that API needs a cap. Chat and Responses are sent none, so a server's own limit applies. |
| `--silence-timeout` | `600` | How many seconds a model's server may send nothing at all: before the host gives up and asks once more. See below. |
| `--compact-at` | `150000` | Tokens before the mind summarises the conversation and carries on, unless a [trim](#making-a-mind) is enough. `0` never does. |
| `--trim-keep`, `--trim-at` | none | The [trim](#making-a-mind) of a mind made without one: `--trim-keep` results stay whole, from `--trim-at` tokens, or `--compact-at`'s. See [Long conversations](#long-conversations). |
| `--no-fallbacks` | off | Turns off the API's fallback model for a request Claude declines. |
| `--mind-tools` | `fork,spawn,clone_hand,release_hand,tell,wait,end` | A comma list of the mind's own tools to offer: any of those seven, and `background`, which brings `cancel` with it. `''` offers none. |
| `--max-wakes` | `5` | How many returns from the background may wake a mind at rest after the owner last wrote. `0` lets none. Those past it wait for the owner's next prompt. |
| `--max-retries` | `10` | How many times in a row a mind asks a busy or unreachable model again by itself, after a wait of 30 seconds doubling to five minutes, or a longer `retry-after`: 28 to 37 minutes of waits by default without one. `0` stops at the first failure, as any other failure does. |
| `--max-forks` | `64` | Total child minds under one root, forked or spawned; each fork or spawn splits what's left between parent and children. `0` none; `unlimited` leaves it to the hand's `clone`. |
| `--max-clones` | `4` | A mind's `clone_hand` clones not yet released. |
| `--tool-images` | the API's | Where the model is shown the images a tool returned: `tool`, in its result, or `user`, in the user's turn after the step's results. By default `tool` for the Messages and Responses APIs, and `user` for Chat Completions, which refuses an image in a tool message. |
| `--all-thinking` | off | Send the model every step's thinking, not only the newest's. Claude takes the newest without the older; a server that reads its cache of a conversation only up to the first change, such as a local one, reads it whole with this. Only the models behind the Messages API are sent it, the host's own and those of `--models`; while a mind asks one of them, after a switch too, or a model the host no longer offers and so asks with its own, a [trim](#making-a-mind) counts that thinking in when it is due and in what it must halve. |
| `--max-images` | `3` | Keep the newest images in model requests, counting whole results. New results can exceed this count within the byte limit. Past it, a trim keeps the newest half, rounded up, so the images after it add to the conversation, and the model's cache reads on, until the count is reached again. A trim for `--max-image-bytes` alone keeps as many as fit. |
| `--max-image-bytes` | `25165824` (24 MiB) | The base64 image data a mind keeps in its window, newest first: keep it under what the API accepts with room for the text, such as `14680064` (14 MiB) for Amazon Bedrock's 20 MB. At least 1 MiB. |
| `--no-images` | off | Every image a one-line note, for a model that reads none. |

| `hand` and `run` | Default | |
| --- | --- | --- |
| `--url` | `ws://127.0.0.1:7878` | The host: `mensor serve`, or [a worker](docs/cloudflare.md) on Cloudflare. `hand` only. |
| `--mind`, `--hand` | | Its mind and its name in it. `run` uses `--mind main` and the hand `local`. |
| `--dir` | `.` | Where commands run. |
| `--clones` | `<dir>.clones` | Where clones are copied. A process starts a hand on every copy there for its mind, so each needs its own, and a second is refused once the folder is there: when the first has cloned, or runs a harness. |
| `--capabilities` | `commands,files,clone` | What it can do. `''` is none, for a hand of harnesses alone. |
| `--harness` | none | `NAME=PATH`: a [harness](#hands) to offer as the capability `NAME`. Repeat it for more. |
| `--harness-policy` | none | `NAME=JSON` or `NAME=@FILE`: the policy that harness runs under. |
| `--harness-dir` | `<clones>/.state/<ID>/NAME` | `NAME=DIR`: where its session lives, relative to `--dir`. A clone's is always its own state folder's. |
| `--harness-env` | none | `NAME=VAR[,VAR…]`: more of the hand's variables that harness is given. Never its token or model keys. |
| `--harness-share` | none | `NAME`: a harness whose sessions are shared that the hand may still be cloned with. |

| Variable | Default | |
| --- | --- | --- |
| `MENSOR_TOKEN` | none | The host's bearer token, or a hand's. |
| `MENSOR_POSTGRES` | none | A Postgres URL, in place of `--store`. |
| `ANTHROPIC_API_KEY` or `ANTHROPIC_AUTH_TOKEN` | none | Claude's Messages API. The auth token goes as a plain bearer, for a gateway. `ANTHROPIC_BASE_URL` moves it, without the `/v1`. |
| `OPENAI_API_KEY` | none | Chat Completions (OpenAI, OpenRouter, most others) and OpenAI's Responses API. `OPENAI_BASE_URL` moves it, `/v1` included. Set it to any value, such as `none`, for a server that needs no key. |
| `MENSOR_LOG` | `info` | The log level, on standard error. |

The Messages API needs Claude 4.6 or later. The model sees at most 96 KiB
of result text per step, a long result losing its middle. The mind keeps
up to 24 MiB of base64 image data in its active window, leaving out older
images first, even those the model has yet to see: a request then stays
under the 32 MB most platforms serving Claude accept (Anthropic's own API
takes 128 MB, Amazon Bedrock 20 MB, which needs `--max-image-bytes`).
The history keeps the full results.
Summaries use text alone. If the API refuses what a request with images
holds (400, 413, 415 or 422), the mind leaves those images out of future
requests and asks again at once without them. Any other failure keeps the
images.

A model that has frozen is given up on when its server sends nothing for
10 minutes, or only signs of life for as long, and is asked once more:
about 20 minutes in all. One that keeps writing is never cut off. If its
server is known to send a sign of life while it loads a model or reads a
long prompt, set `--silence-timeout` a little above how often: with `75`,
one that has gone silent takes two and a half minutes in all, and one whose
server still sends those the 20. Above `600` it is the limit for both: one
that sends only signs of life is waited for that long too. Connecting may
take 10 seconds.

A model that is busy, overloaded or unreachable (408, 409, 429, 5xx, a
lost connection) is asked again up to four times within the request, after
waits of about 15 seconds in all, or after the `retry-after` it asks for
when that is two minutes at most. The API's `x-should-retry` overrides the status either
way. If the model still fails, or asks for a longer wait, the mind waits
and asks again by itself, so one outage does not stall a tree of forked
minds until someone notices. It waits 30 seconds, doubling up to five
minutes, less up to a quarter that each mind's name decides, so that
children that failed together ask again apart; or as long as
`retry-after` asks, up to an hour, when that is longer. Its state is
`retrying` meanwhile, and a parent's `wait` hears it as retrying, not at
rest. The owner's prompt or an interrupt cuts the wait short; a message
from a parent or a child joins the request after it. A restarted host, or
a mind that rested with no hand, waits the whole time again.

After `--max-retries` such failures in a row the mind stops, as any other
failure stops the turn until a prompt. So does, once the host has sent it
again as above, a request that may have been billed: a reply cut off after
the model began, or one the host gave up waiting for. And so do a bad key (401), a missing model (404), a spent account
(`insufficient_quota`, or Claude's `enforced_spend_limit_reached`) and a
request the API refuses. A reply, a summary or the owner's prompt renews
the count.

### Long conversations

A mind that runs long trims or sums up. A trim asks no model: it shows
every result but the newest few as a one-line note, keeping the mind's
own words and calls, and the model reads the conversation again from the
first result it left out. A summary is a model call that writes the
conversation anew, and the model reads all of it again. Both are one
pause; a summary's is longer.

For a mind whose results are mostly what a tool saw (a screen, a page, a
command's output), trim first: such results go stale, and a trim pauses
for no model call. A trim that would not halve the conversation is not
made, so the cache is rewritten seldom. Keep the few results the next steps build on, such
as `--trim-keep 8`.

## API

| Request | Does |
| --- | --- |
| `GET /v1/minds` | Every mind you may reach that has not ended, without its `report`. |
| `GET /v1/minds/{m}` | `state`, `hands`, `waiting`, `watching`, `background` (the calls it runs in the background), `held` (those that ended past `--max-wakes`), `retrying` (while it waits to ask a model that failed again: `error`, `retries` in a row and `waitMs`), `length`, `report` (at rest: what it `said`, or why it `failed` or `paused`; with calls in the background, `resting`, with what it `said` and how many in `background`; `"ended"` once it has), `origin` and its settings. |
| `PUT /v1/minds/{m}` | Makes `m` with settings of its own: [below](#making-a-mind). |
| `POST /v1/minds/{m}/prompt` | `{"text", "key"?}`: 202 stored, 409 if `m` ended. A `key` makes retries safe: 200 if stored already, 409 if with other text. A mind forked or made `from` another keeps that one's keys. Mid-turn, it [steers](#hands) the turn. |
| `POST /v1/minds/{m}/interrupt` | Stops the turn, and every call in the background, at rest too. |
| `POST /v1/minds/{m}/release` | `{"hand"}`: releases that hand. |
| `PUT /v1/minds/{m}/model` | `{"model", "effort"?}`: from its next request on, `m` asks another model the host offers, at that effort or the host's. Its history, hands and turn carry on; a `switched` item records it, so a restart keeps it and the children it forks or spawns after it ask it too, but for those given another. While a host no longer offers a mind's model, that mind asks the host's own, at the host's effort. `GET` says it as `switched`. 400 a model or effort not offered, 409 if `m` ended. |
| `POST /v1/minds/{m}/trim` | `{"keep"?}`: from now on, shows every result but the newest `keep` (its own `trim`'s, or none) as a one-line note. One the model has not seen stays whole, but every image is a note. |
| `POST /v1/minds/{m}/end` | Stops the turn, releases every hand and takes no new prompt, and ends every child `m` forked or spawned, and theirs. Ending a child deletes its copy of the directory. A mind made `from` `m`'s history is no kin, and carries on. A host that stopped before they ended ends them as it starts, before any of them runs. The history stays, until it is deleted. |
| `DELETE /v1/minds/{m}` | Deletes `m`, which must have ended, and every mind it forked or spawned, and theirs: [below](#deleting-a-mind). |
| `GET /v1/minds/{m}/history?after=` | Up to 512 items from index `after`, and the next cursor. |
| `GET /v1/minds/{m}/events?after=` | The same as server-sent events, live, plus `writing` events that stream each reply. A reply's text comes before the step that holds it, and no text comes after the items that ended its request. Resume with `after` as the last id plus one. |
| `GET /v1/minds/{m}/media/{at}/{i}` | The bytes of image `i` of the outcome at index `at`. Its `ETag` is its `sha256`: a private cache may keep it, and asks with `If-None-Match` each time, which a 304 answers. A history and its events describe each image (`mediaType`, `width`, `height`, `bytes`, `sha256`) and never carry it. |
| `DELETE /v1/tokens/{t}` | Revokes the token `mensor token` made that has the name `t`, such as `m.3fa9c21b`: 204. What it opened ends. Only the host's own token may, else 403. See [docs/security.md](docs/security.md#revoking-one). |
| `GET /v1/minds/{m}/attach` | The WebSocket `m`'s hands dial. |

- `state` is `idle`, `thinking`, `working`, `waiting` (for a hand named in
  `waiting`, or for its first), `retrying` (its model failed in a way that
  may pass, and it asks again after a wait) or `ended`. `origin` is `root`,
  `fork` (with `parent` and `inherited`, 0 for a spawn's child) or `from`
  (with `from`).
- With `MENSOR_TOKEN`, send `Authorization: Bearer <token>`; `mensor token
  --mind m` makes one for `m` and its children alone, with `--expires 12h`
  one that ends by itself. See
  [docs/security.md](docs/security.md#tokens).

### Making a mind

A hand that connects to a root no one made starts it with the host's
settings. `PUT` first to give it its own, fixed from then on but for a
[switch](#api) of its model:

| Field | |
| --- | --- |
| `model` | `--model` or one of `--models`, without its API prefix. |
| `effort` | For the Messages API `low` to `max`; for the others any the server takes. |
| `system` | The system prompt. |
| `trim` | `{"keep", "at"?}`: once a request would hold `at` tokens (`--compact-at` if that is sooner or `at` is left out), every result but the newest `keep` is shown as a one-line note from then on, if that at least halves the conversation (the system prompt and tools aside). The mind's own words and tool calls stay. It summarises only when a trim cannot. Off unless given, or the host's `--trim-keep`. |
| `from` | `{"mind", "at", "hand"}`: start from `mind`'s first `at` items, keeping its hand `hand`, such as a VM restored from a snapshot taken then. The other hands stay behind. Its model may be behind another API than that mind's. |

A setting left out is the host's, or with `from`, that mind's as it asked
at `at` after any [switch](#api), except an effort when the body names
another model. It answers
201 made, 200 made the same way before, 409 made otherwise, 404 no such
`from`, 403 a `from` the token does not reach, and 400 a bad name (a `.`,
or over 55 bytes), model, effort or `from`.

### Deleting a mind

`DELETE /v1/minds/{m}` removes the histories and settings of `m` and every
mind it forked or spawned, and theirs, for good: all of them or, if the
host stops midway, none. Asking again is safe.

- 409 if `m` has not ended: `end` it first. 409 too, naming it, while a
  mind made `from` one of them is left, ended or not, since it reads their
  items: delete that one first.
- Only the host's own token deletes: a mind's gets 403.
- What is left of each is its name, which `GET` shows as an ended root of
  one item. The name is used up: `PUT` and a prompt get 409, and a hand is
  closed with 4003, so no hand, token or clone of the old mind ever reaches
  a new one.
- A delete does not wait for a hand that is away. When that hand is back it
  is let go as if the mind had only ended, and deletes its clones' copies
  then. One that never comes back leaves them where they are, and a hand's
  own directory is never deleted.
- An event stream of a deleted mind ends.
- Every mind on the host waits while it runs: for SQLite about a second for
  each 100 MB deleted, which its log takes as much free disk for meanwhile.
- What may still be read of the text, and how to give its space back to the
  disk, is in [docs/security.md](docs/security.md#deleted-text).

## Install

Each release has static Linux binaries for x86-64 and arm64:

```bash
v=0.8.0 f="mensor-$v-$(uname -m)-unknown-linux-musl.tar.gz"
curl -fLO "https://github.com/Savid/mensor/releases/download/v$v/$f"
curl -fLO "https://github.com/Savid/mensor/releases/download/v$v/SHA256SUMS"
sha256sum -c --ignore-missing SHA256SUMS && tar -xzf "$f" && "${f%.tar.gz}/mensor" --version
```

Or from source, naming the package, as the repository holds the harnesses
too: `cargo install --locked --git https://github.com/Savid/mensor mensor`.

On a Mac, build from source, with Apple's Command Line Tools: no release has
macOS binaries. mensor runs there, and so do [harnesses](#building): tty-,
desktop- and agent-harness are tested on one. A hand's commands and every
harness need macOS 14.2 or later, and someone logged in at the Mac's screen
who starts the hand there, as both run in launchd jobs of that login.
[docs/security.md](docs/security.md#commands) says what macOS then asks, and
[desktop-harness](harnesses/desktop/macos/README.md) which access it needs.

The image, for x86-64 and arm64, is `ghcr.io/savid/mensor` (`0.8.0`, `0.8`,
`latest`): [examples/docker](examples/docker) runs a host and hands from it.
Binaries and image are built with Postgres, and attested:
[verify them](docs/releasing.md#verify).

## Building

`make build` makes `mensor`, and its halves `mensor-mind` (`serve`) and
`mensor-hand` (`hand`), so a machine carries only what it runs. The
`postgres` feature adds 0.9 MB to a host.

![What each runtime is built from: the hosts on top, and under them the pure crates, the same ones wherever they are needed. mensor is 5.4 MB, mensor-mind 4.9 MB and mensor-hand 2.5 MB, stripped, for x86-64.](docs/images/crates.svg)

The pure crates do no I/O and read no clock, so their tests drive them
directly and the Cloudflare worker reuses them unchanged.
[AGENTS.md](AGENTS.md) has the commands and rules for working here.

The harnesses are programs of their own, in `harnesses/`, built with
`make build-harnesses` (at `target/harness`). None depends on mensor's crates.
[harness-kit](harnesses/kit) has what they share: the contract,
[HARNESS.md](harnesses/kit/HARNESS.md), the daemon, the CLI and the
conformance checker. On a Mac the target builds all but watch-, android- and
mensor-harness, which need Linux.

| Harness | Drives |
| --- | --- |
| [tty-harness](harnesses/tty) | Any program in a pseudo-terminal |
| [watch-harness](harnesses/watch) | Several commands at once, such as services, log followers and probes: one timeline, and a wait for the first line that matters |
| [android-harness](harnesses/android) | An Android device's screen, from the device itself: `make build-android` |
| [desktop-harness](harnesses/desktop) | Linux and [macOS](harnesses/desktop/macos/README.md) desktops through accessibility, screenshots and input |
| [browser-harness](harnesses/browser) | A headless Chromium it owns |
| [amp-harness](harnesses/amp) | Amp threads, through the Threads API |
| [agent-harness](harnesses/agent) | Threads of coding agents, Codex and Claude Code, in their real CLIs |
| [mind-harness](harnesses/mind) | Other mensor minds, through a host's API: ask one, wait for it, read it |
| [mensor-harness](harnesses/mensor) | A mensor deployment of its own: make minds with the hands and models its policy allows, ask them, end them |

## Docs

- [docs/protocol.md](docs/protocol.md): what a mind and its hands say.
- [docs/security.md](docs/security.md): what commands are kept from, and tokens.
- [docs/postgres.md](docs/postgres.md): a host on Postgres.
- [docs/cloudflare.md](docs/cloudflare.md): a mind as one Durable Object. It cannot fork or spawn.
- [docs/releasing.md](docs/releasing.md): verifying and cutting a release.
- [examples/](examples): your own hand, one that returns images, hands in
  containers, opencode as a hand.

## License

[MIT](LICENSE)
