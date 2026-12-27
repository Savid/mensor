# A mind as one Durable Object

`crates/cloudflare` runs mensor on Cloudflare Workers. Each mind is one
Durable Object holding its history, a hand of its own, `local`, and that
hand's files in the object's SQLite. The two pass
[the protocol](protocol.md)'s messages in memory. Other hands dial in from
where they run, with any harness: a phone, a laptop,
[a mensor of its own](../harnesses/mensor), or
[the minds of one you run](../harnesses/mind) at home, which need no address the
worker can reach.

A prompt wakes the object, and it sleeps when it has nothing to do, **while a
hand works for it too**. Cloudflare keeps the hand's connection meanwhile and
does not bill the wait: a result wakes the mind.

![A request, or a hand's dial, reaches a Worker, which finds the Durable Object named after the mind. Inside, the mind and its own hand pass calls in memory, and the history, the hand's memory and its files are tables in the object's SQLite.](images/cloudflare.svg)

## Run it

Needs Node (the version in `.node-version`) and `make tools` for
worker-build. `CLOUDFLARE_INCLUDE_PROCESS_ENV` hands the worker every
variable of the shell that starts it, so start from an empty one:

```bash
cd crates/cloudflare
env -i PATH="$PATH" HOME="$HOME" CLOUDFLARE_INCLUDE_PROCESS_ENV=true \
  ANTHROPIC_API_KEY="$(cat path/to/anthropic.key)" \
  npx wrangler@4.160.1 dev
```

```bash
api=127.0.0.1:8787/v1/minds
curl -s -X POST $api/m/prompt -H 'content-type: application/json' \
  -d '{"key":"1","text":"Fetch example.com and save its title to title.txt."}'
curl -sN $api/m/events
```

To deploy:

```bash
npx wrangler@4.160.1 secret put ANTHROPIC_API_KEY
npx wrangler@4.160.1 secret put MENSOR_TOKEN
npx wrangler@4.160.1 deploy
```

## Connect a hand

Give each hand a token for its mind alone, made with the worker's
`MENSOR_TOKEN`, and dial the worker:

```bash
hand_token="$(mensor token --mind m)"   # MENSOR_TOKEN holds the worker's
MENSOR_TOKEN="$hand_token" mensor hand --mind m --hand laptop --url wss://mensor.example.workers.dev
```

It is a hand as on any host: its tools join the mind's, a call it was running
as the connection dropped is settled when it is back, and its token
[expires or is revoked](security.md#tokens) the same way. The mind's own hand
has the name `local`, so another of that name is refused.

**On an Android phone**, the release's static `mensor` needs two things the
system has elsewhere, or not at all:

- `SSL_CERT_DIR=/system/etc/security/cacerts` in its environment, to trust the
  phone's certificates;
- an `/etc/resolv.conf` that names a DNS server, such as `nameserver 1.1.1.1`,
  to look the worker up. With root, a bind mount in the hand's own mount
  namespace gives it one, and changes nothing else on the phone.

## Configuration

| Variable | Default | |
| --- | --- | --- |
| `ANTHROPIC_API_KEY` or `ANTHROPIC_AUTH_TOKEN`, `OPENAI_API_KEY` | none | The model's credential, a secret. The API is picked as for [a host's `--model`](../README.md#configuration). |
| `MENSOR_TOKEN` | none | The bearer token every request needs, a secret. Without it only a loopback `Host` is answered, so a deployed worker refuses every request. |
| `MENSOR_MODEL` | `claude-opus-5-5` | The model a mind asks, unless it was made with its own. |
| `MENSOR_MODELS` | none | A comma list of more models a mind may be [made](../README.md#making-a-mind) with, each named as `MENSOR_MODEL` is. A mind is not made on one whose credential is not set, or that is there twice. |
| `MENSOR_EFFORT`, `MENSOR_SYSTEM` | none | The effort, for `MENSOR_MODEL` and the models behind its API, and the system prompt, of a mind made without its own. |
| `MENSOR_FALLBACKS` | on | `off` turns off the API's fallback model for a request Claude declines. |
| `MENSOR_COMPACT_AT` | `150000` | Tokens before the mind summarises; `0` never does. |
| `MENSOR_TRIM_KEEP`, `MENSOR_TRIM_AT` | none | The mind's trim, as a host's `--trim-keep` and `--trim-at`. |
| `MENSOR_MAX_RETRIES` | `10` | How many times in a row the mind asks a busy or unreachable model again, as a host's `--max-retries`. |
| `ANTHROPIC_BASE_URL`, `OPENAI_BASE_URL` | the API's | Another address for the API. |
| `MENSOR_RECOVERY_MS` | `30000` | How soon an object stopped mid-work is woken. |
| `MENSOR_IDLE_MS` | `60000` | How long a hand that pings may be silent before it is dropped. |

## The API

[A host's](../README.md#api), but for `model` and `trim`. The first prompt or
hand to a name starts its mind with the worker's settings, and `GET` is 404
until then. `PUT` first to give it its own, here with `MENSOR_MODELS` set to
`claude-haiku-5-5`:

```bash
curl -X PUT https://mensor.example.workers.dev/v1/minds/judge \
  -H "Authorization: Bearer $MENSOR_TOKEN" -H 'Content-Type: application/json' \
  -d '{"model": "claude-haiku-5-5", "system": "You are a judge."}'
```

- **It is not made `from` another's history,** which is in another object: 501.
- **`GET /v1/minds` asks each mind that has not ended,** and so wakes it: one
  more object holds their names, as Cloudflare lists no objects. It fails past
  [10,000 minds](https://developers.cloudflare.com/workers/platform/limits/#subrequests),
  and past 1,000 or fewer on the free plan.
- **A deleted mind's text can be got back for 30 days,** and short messages and
  small images for longer, by whoever may edit the worker:
  [Deleted text](security.md#deleted-text).

A mind is offered none of its own tools: it does not fork, run calls in the
background or have kin to talk to. A hand's
[mensor-harness](../harnesses/mensor) gives it other minds.

Its own hand, `local`, has:

| Capability | Tools | Backed by |
| --- | --- | --- |
| `files` | `read`, `write`, `edit`, `list` | A row per file in the `files` table |
| `fetch` | `fetch` | The platform's `fetch`: the first 256 KiB of a body, within a minute |

## How an object works

- **The alarm is its only worker.** A prompt is stored, sets the alarm for
  now, and is answered. The alarm then asks the model or runs a call, one
  at a time, until the mind is idle. An interrupt stops it waiting at once.
  So does a prompt while the model answers: the request is aborted, what it
  wrote so far is the last anyone is told of it, and the model is asked
  again with the prompt. A call the alarm has not started when a prompt
  arrives does not run; one it is running finishes.
- **A wake has a budget:** 32 pieces of work or eight minutes, then it sets
  the alarm again. A model request gets four minutes and four retries.
- **A model that may come back is waited for on the alarm.** When the
  model is still busy or unreachable after its retries, the mind waits, as
  on a host, and the object sets the alarm for the end of that wait, which
  asks it again. A prompt sets the alarm for now, and so cuts the wait
  short. An object stopped mid-wait wakes on that alarm too. A request
  that ran out of its four minutes, or broke off after the model began,
  may have been billed: the mind stops after it, as for any failure.
- **A stop is recovered.** Work sets the alarm `MENSOR_RECOVERY_MS` ahead,
  so an object stopped by a deploy, crash or eviction wakes and goes on:

| It stopped while… | On waking |
| --- | --- |
| asking the model | It asks again. |
| a `files` call ran | The call and its outcome were stored, or neither and the model is asked again. Unknown if a wake ended between the reply and the call. |
| a `fetch` call ran | It may have run, so its outcome is unknown and it is not made again. |

- **A hand's connection outlives the object's memory.** The platform answers
  its pings, and keeps with it the hand's name and token. Waking, the object
  loads the mind from its history and takes the hands still connected to be
  so. A connection that is cut, as a stopped object's are, is dialled again,
  and the hand's hello settles what it was sent. A deploy leaves the
  connection of a mind that sleeps within
  [five minutes](https://developers.cloudflare.com/durable-objects/deployments/durable-objects-code-updates/);
  an `immediate` one cuts it.
- **A token's end wakes it,** to close what the token opened.

## Limits

- A file is at most 8 MB, a row. A result may have any images a hand
  sends, and 1 MiB of output beside them: one with more is an error that says so.
- A mind sends its model at most 8 MB of images, in base64: past that it
  leaves the older out, and all of them when one result alone is more. An
  object has 128 MB of memory, or less, as it may share it with others: a list
  has each mind load what it shows its model, so ask seldom for one of minds
  that see many images.
- Deleting a mind takes about 7 s of CPU for each GB it stored, and Cloudflare
  stops a request at 30 s unless `limits.cpu_ms` in `wrangler.toml` says more.
- A hand whose machine vanished is dropped after a minute, as by `mensor serve`,
  once the mind is next asked anything: nothing wakes it to look. A hand of
  your own that does not send the text `ping` is listed until Cloudflare drops
  its connection, which took a phone in airplane mode over 15 minutes.
- As on any host, a call that hand was running holds the turn until it is back,
  and a prompt or an interrupt waits too. `release` lets go of one that is not
  coming, and uses its name up.
- Following `events` keeps a mind awake, and billed, for as long as the stream
  is open.
- A connection that says no hello is not closed for it, but costs nothing.
- The tests run on workerd, Cloudflare's runtime, not on its network. The
  phone's checks above were made there, on a rooted Note10.
