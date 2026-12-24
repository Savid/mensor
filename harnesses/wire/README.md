# wire-harness

The wire between two programs, behind the [harness contract](../kit/HARNESS.md). A relay stands in front of a server,
passes on every byte as it came, and records each exchange. A rule breaks a chosen one on purpose: so a caller sees what
a service really sent, and proves what its client does when the network fails.

```sh
wire-harness relay --listen 8098 http://127.0.0.1:8099        # stand in front of 8099; point the client at 8098
wire-harness relay --to http://127.0.0.1:8099 --rules '[
  {"do": "reset", "after": 300}, {"do": "status", "status": 529, "times": 2, "headers": ["retry-after: 1"]}]'
wire-harness show --wait 4                                    # once four have ended: what each was, and how it ended
wire-harness show 1                                           # one again, with more of its bodies or messages
wire-harness relay --to http://127.0.0.1:8099 --rules '[]'    # break nothing more
wire-harness stop                                             # ends the relays
wire-harness schema                                           # every command and its bounded input, as JSON Schema
```

A session is in `./.wire-harness`, or where `--dir` says: a command run elsewhere starts another.

One `relay` may do it all: `--listen`, the server and the rules. What `show` said of mensor behind such a relay, whose
client cut off once and turned away twice got through the fourth time:

```
relay http://127.0.0.1:8192 to http://127.0.0.1:8191
#1 17:04:40.260 :8192 POST /v1/chat/completions 200, sent 144 B, got 300 B, first byte 0 ms, 34 ms, reset by rule 1 after 300 B
> POST /v1/chat/completions HTTP/1.1
> content-type: application/json
> authorization: Bearer [hidden 3fa9, 18 B]
> accept: */*
> host: 127.0.0.1:8192
> content-length: 144
> body, 144 B:
{"model":"fake","stream":true,"stream_options":{"include_usage":true},"messages":[{"role":"user","content":"(Hand h joined. It can: .)\n\nhi"}]}
< HTTP/1.1 200 OK
< Server: BaseHTTP/0.6 Python/3.13.5
< Date: Thu, 24 Dec 2026 17:04:40 GMT
< content-type: text/event-stream
< connection: close
< body, 300 B:
data: {"id": "x", "object": "chat.completion.chunk", "model": "fake", "choices": [{"index": 0, "delta": {"role": "ass…

data: {"id": "x", "object": "chat.completion.chunk", "model": "fake", "choices": [{"index": 0, "delta": {"role": "assistant",
#2 17:04:41.298 :8192 POST /v1/chat/completions 529, sent 144 B, got 0 B, first byte 0 ms, 0 ms, answered by rule 2: the server never got it
> request as #1's
< HTTP/1.1 529 Injected
< retry-after: 1
< content-length: 0
#3 17:04:42.300 :8192 POST /v1/chat/completions 529, sent 144 B, got 0 B, first byte 0 ms, 0 ms, answered by rule 2: the server never got it
> request as #2's
< response as #2's
#4 17:04:43.302 :8192 POST /v1/chat/completions 200, sent 144 B, got 1550 B, first byte 0 ms, 274 ms, complete
> request as #3's
< response as #1's
< body, 1550 B:
data: {"id": "x", "object": "chat.completion.chunk", "model": "fake", "choices": [{"index": 0, "delta": {"role": "ass…

data: {"id": "x", "object": "chat.completion.chunk", "model": "fake", "choices": [{"index": 0, "delta": {"role": "ass…

data: {"id": "x", "object": "chat.completion.chunk", "model": "fake", "choices": [{"index": 0, "delta": {"role": "ass…

data: {"id": "x", "object": "chat.completion.chunk", "model": "fake", "choices": [{"index": 0, "delt
[925 B more: show --exchange 4 --part response --from 625]
```

Each exchange has a line: its number, when it began (UTC), the relay's port, the request, the status, the bytes of each
body, how long until the first byte of the answer and until the end, and how it ended: `complete`, or who left, closed
or reset, or which rule. Under it are its heads and the start of its bodies, and for one like the exchange before it,
only what differs. A date, and a length that is the body's, are not told as a difference.

| Command | Input | Stops with |
|---|---|---|
| `relay` | `to` (operand): `http://HOST:PORT`, `https://HOST` or `tcp://HOST:PORT`; `listen`, a port, a free one if not given; `rules`, in place of the relay's own, `[]` for none. For a server that has a relay, it changes that one. | done, with the address for the client and what is new; refused by the policy, or for a rule that cannot be; error when it cannot listen |
| `show` | `wait`, how many more must end or be held first, and `timeout_ms` (30000); or `exchange` (operand), with `part` (`request` or `response`) and `from` | done; bound when fewer came, with what did |
| `stop` | | done: the relays, their connections and the record are gone |

Exit codes: 0 done, 2 bound, 64 refused, 1 error.

`show` and `relay` give each exchange once, whether it ended before the call or during it, and once more when one shown
open or held has ended. Of an open WebSocket they give the messages since. `show N` gives any that is kept, at any time.

## Rules

A relay's rules are a list. Each new exchange is taken by the first rule that matches it and has times left, so the list
is a script: reset one, pass one, answer two with 529.

| `do` | What happens | With |
|---|---|---|
| `reset` | The connection is reset (RST) on both sides: before the server gets the request, or once `after` bytes of the answer's body have passed, exactly | `after` |
| `close` | The same with an orderly close (FIN): a body of no stated length then looks whole | `after` |
| `hold` | Nothing passes either way and neither side is told, as when a network goes silent: for `ms`, a delay, or until the rules change or the client closes its side. One piece already on its way may still pass | `after`, `ms` |
| `lose` | The server gets the request and answers; the client gets none of it but a `100 Continue`, and a reset. So a client that tries again asks twice for what was done once | |
| `status` | The client is answered in the server's place, which never gets the request, though it must be there to connect to | `status`, `headers`, `body` |
| `pass` | Nothing: the exchange is left alone, and no later rule takes it | |

`match` is plain text, not a pattern, looked for in `METHOD PATH?QUERY` as the client sent it. `times` is how many exchanges the rule takes,
1 if not given. `after` counts the body without the sizes of its chunks, and as it is on the wire if it is compressed; 0
is right after the head. For what is not HTTP, it counts all the server sent. A rule whose bytes never came says so on
the exchange's line.

`exchange` breaks one that is open, such as a WebSocket or a long stream, with `reset`, `close` or `hold`: now, or once
`after` more bytes have come.

New rules take the place of the old at once. What an old one held goes on as if it had only been slow, unless a new one
holds the same exchange: then nothing passes between.

## What passes unchanged

With no rule, each side gets the bytes the other sent, as they come: a stream as it streams, a kept connection kept,
pipelined requests, trailers, upgrades, and one side closed while the other still sends. A reset on one side is a reset
on the other, once what came before it has arrived. A property test sends both ways whatever it likes, split anywhere.
Reading along happens beside that, and what cannot be read as HTTP/1.1 still passes.

What does differ, and cannot be helped or is worth it:

- The client connects to the relay, so a server that is not there shows as a reset, not a refusal; the exchange says
  `cannot connect`.
- The client's `Host` is the relay's address. For `http://` it passes so. For `https://`, whose servers are told apart
  by it, it is replaced with the server's, and nothing else is.
- While a rule may yet take a request, and for `https://` always, a request's head goes on once it is whole.
- A segment may be split or joined on the way, as on any network. A relay holds a buffer more, so a slow client slows
  its server a little later.
- 150 connections are open at once; more wait to be accepted.
- TCP's urgent data, which hardly anything uses, is not passed.

HTTP/1.1 is told apart into exchanges, and a WebSocket's messages with it, `permessage-deflate` undone. HTTP/2 without TLS,
gRPC and what is not HTTP pass as raw bytes, a connection one exchange, which `reset`, `close` and `hold` take. An
`https://` server is spoken to in HTTP/1.1, which is all it is offered, and its certificate is checked against the
system's, or those in the file `SSL_CERT_FILE` names (`--harness-env NAME=SSL_CERT_FILE` on a hand). The client speaks
to the relay without TLS, so no certificate authority of the relay's own is needed.

## Credentials

The value of a header or query parameter named for a credential (`authorization`, `cookie`, `x-api-key`, `?key=`,
`access_token`, `accessKey` and the like), of any header that begins with `Bearer` or `Basic`, and of a WebSocket
subprotocol that carries one, is shown as `[hidden 3fa9, 51 B]`: the same digits, within a session, for the same value,
so a token that changed shows as changed. That value is hidden wherever else the same exchange repeats it as it was or
percent-decoded, if it has 6 bytes or more: in other headers, the path, bodies, messages and close reasons. In what is
not read as HTTP, on a `tcp://` relay too, each line like a header or a request's first is shown the same way.

A credential that is only in a body, such as a login's answer, is shown: it is what was sent. So is one in another form,
such as a password a server took out of `Basic`, or in what is no text. Nothing that passed is written to a file or a
log. It is in the daemon's memory until `stop`.

## What is kept

The latest 1000 exchanges; 256 KiB of each body, from its start; 256 KiB of a WebSocket's messages, the latest, 4 KiB
of each; and 64 MiB in all, past which the oldest lose their heads
and bodies. When 1000 are open, or 100 requests of one connection wait for answers, what else comes on a connection
passes and is one exchange, not told apart. `show` gives the start of each body, unpacked if it
is gzip or deflate, and says how to ask for more: `show --exchange 3 --part response --from 1000`. For a WebSocket,
`--from` is a message's number. One call shows at most 50 exchanges, and past about 12 KB each is its line alone.

## Policy

| Field | |
|---|---|
| `listen` | The IP address every relay listens on. `127.0.0.1` if not given, so only this machine reaches it. |
| `to` | The servers a relay may stand in front of: `HOST`, for any port, or `HOST:PORT`, as the caller names them. Any if not given: a hand with a shell reaches them all without a relay. |

Give `to` on a hand that has no shell, since a relay reaches whatever its machine does:

```sh
mensor hand --mind m --hand h --harness wire=/usr/local/bin/wire-harness \
  --harness-policy wire='{"to": ["127.0.0.1", "api.example.com:443"]}'
```

`schema` reports `"sessions": "independent"`: each daemon has relays, rules and a record of its own. Only a port is
taken once.

## Building

From the repository's root:

```sh
cargo build --profile harness --locked -p wire-harness   # target/harness/wire-harness
cargo test -p wire-harness                               # needs openssl, for a certificate
```

Dependencies beside harness-kit and serde_json, all in the workspace's lock before it: `rustls` with ring and
`rustls-native-certs`, for an `https://` server; `httparse`, to read heads; `miniz_oxide`, to show what gzip and deflate
hold; and `rustix`, to wait on two sockets at once and to reset one, without `unsafe`. No
async runtime: two threads a connection, which block.
