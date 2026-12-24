# wire-harness

The wire between two programs, behind the [harness contract](../kit/HARNESS.md). A relay stands in front of a server,
passes on every byte as it came, and records each exchange. A rule breaks a chosen one on purpose: so a caller sees what
a service really sent, and proves what its client does when the network fails.

```sh
wire-harness relay --listen 8098 http://127.0.0.1:8099        # stand in front of 8099; point the client at 8098
wire-harness rule --do reset --match /v1/chat --after 300     # cut the next answer after 300 bytes of its body
wire-harness rule --do status --match /v1/chat --status 529 --times 2 --header 'retry-after: 1'
wire-harness wait --count 4                                   # until four exchanges have ended
wire-harness show 1                                           # one in full: heads, bodies, WebSocket messages
wire-harness show --exchange 1 --to 4                         # and the next three, each as what differs from the last
wire-harness list                                             # the relays, the rules left, the latest exchanges
wire-harness stop                                             # ends the relays
wire-harness schema                                           # every command and its bounded input, as JSON Schema
```

What `wait` said of mensor behind that relay, whose client cut off once and turned away twice got through the fourth
time:

```
#1 16:06:27.053 :8098 POST /v1/chat/completions 200, sent 144 B, got 300 B, first byte 0 ms, 37 ms, reset by rule 1 after 300 B
#2 16:06:28.094 :8098 POST /v1/chat/completions 529, sent 144 B, got 0 B, first byte 0 ms, 0 ms, answered by rule 2: the server never got it
#3 16:06:29.096 :8098 POST /v1/chat/completions 529, sent 144 B, got 0 B, first byte 0 ms, 0 ms, answered by rule 2: the server never got it
#4 16:06:30.099 :8098 POST /v1/chat/completions 200, sent 144 B, got 1550 B, first byte 0 ms, 273 ms, complete
```

A line has the exchange's number, when it began (UTC), the relay's port, the request, the status, the bytes of each
body, how long until the first byte of the answer and until the end, and how it ended: `complete`, or who left, closed
or reset, or which rule.

| Command | Input | Stops with |
|---|---|---|
| `relay` | `to` (operand): `http://HOST:PORT`, `https://HOST` or `tcp://HOST:PORT`; `listen`, a port, a free one if not given | done, with the address for the client; refused by the policy; error when it cannot listen |
| `rule` | `do`, `match`, `times` (1), `skip`, and what goes with `do`, below; or `exchange`, one that is open | done |
| `clear` | `rule` (operand), every one if not given | done: the rule is gone, and what it held goes on |
| `wait` | `match`, `count` (1), `timeout_ms` (30000) | done once that many have ended or are held; bound, with those that came and those still open |
| `list` | `match`, `last` (30) | done |
| `show` | `exchange` (operand), `to`, the last of a run; `part` (`request` or `response`), `from` | done |
| `stop` | | done: the relays, their connections and the record are gone |

Exit codes: 0 done, 2 bound, 64 refused, 1 error.

`match` is plain text, not a pattern, looked for in `:PORT METHOD PATH?QUERY`, so `:8098` is one relay's exchanges and
`POST /v1` some of them. Each exchange is returned by one `wait` only, whether it ended before the call or during it, and
once more if it was held and then ends.

## Rules

| `do` | What happens | With |
|---|---|---|
| `reset` | The connection is reset (RST) on both sides: before the server gets the request, or once `after` bytes of the answer's body have passed, exactly | `after` |
| `close` | The same with an orderly close (FIN): a body of no stated length then looks whole | `after` |
| `lose` | The server gets the request and answers; the client gets none of it, and a reset. So a client that tries again asks twice for what was done once | |
| `status` | The client is answered in the server's place, which never gets the request | `status`, `header` (repeat it), `body` |
| `hold` | Nothing passes either way: for `ms`, a delay, or until `clear` or the client leaves | `after`, `ms` |

`after` counts the body without the sizes of its chunks, and as it is on the wire if it is compressed; 0 is right after
the head. For what is not HTTP, it counts all the server sent.

A rule takes exchanges that begin after it is set. The first set that matches and has uses left takes an exchange, so
rules that follow each other script a run of failures. `skip` lets that many matching ones by first. A rule whose
bytes never came says so on the exchange's line.

`--exchange N` breaks one that is open, such as a WebSocket or a long stream, with `reset`, `close` or `hold`: now, or
once `after` more bytes have come. A hold there is a network gone silent: neither side is told.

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
- 500 connections are open at once; more wait to be accepted.

HTTP/1.1 is told apart into exchanges, and a WebSocket's messages with it, `permessage-deflate` undone. HTTP/2 without TLS,
gRPC and what is not HTTP pass as raw bytes, a connection one exchange, which `reset`, `close` and `hold` take. An
`https://` server is spoken to in HTTP/1.1, which is all it is offered, and its certificate is checked against the
system's, or those in the file `SSL_CERT_FILE` names (`--harness-env NAME=SSL_CERT_FILE` on a hand). The client speaks
to the relay without TLS, so no certificate authority of the relay's own is needed.

## Credentials

The value of a header or query parameter named for a credential (`authorization`, `cookie`, `x-api-key`, `?key=`,
`access_token` and the like), of any header that begins with `Bearer` or `Basic`, and of a WebSocket subprotocol that
carries one, is shown as `[hidden, 51 B]`. That value is hidden wherever else the same exchange repeats it: in its
bodies, messages and close reason. A credential that is only in a body, such as a login's answer, is shown: it is what
was sent. Nothing that passed is written to a file or a log. It is in the daemon's memory until `stop`.

## What is kept

The latest 1000 exchanges; 256 KiB of each body, from its start; 256 KiB of a WebSocket's messages, the latest, 4 KiB
of each; and 64 MiB in all, past which the oldest lose their bodies. `show` gives the start of each body, unpacked if
it is gzip or deflate, and says how to ask for more: `show --exchange 3 --part response --from 2000`. For a WebSocket, `--from` is
a message's number.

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
hold; and `rustix`, to wait on two sockets at once, to reset one, and for the limit on open files, without `unsafe`. No
async runtime: two threads a connection, which block.
