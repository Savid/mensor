# Protocol

What a mind and its hands say to each other, each hand over its own
connection; `mensor-protocol` implements it. The protocol keeps nothing:
the mind remembers its history, the hand the call ids it read and the
results it holds.

## Transport

- A hand dials `GET /v1/minds/{m}/attach` on the host as a WebSocket, `m` the
  mind it joins, one message per text frame. In the mind's own process or object, the same messages pass
  in memory.
- With a token, the upgrade needs `Authorization: Bearer <token>`, or gets
  401. Without one, the host answers only a loopback `Host`, and a loopback
  `Origin` if one is sent, else 403. A refusal says why in its body, and on
  Cloudflare in the header `mensor-detail` too.
- A message is a JSON object with a `type`, its fields camelCase. Unknown
  fields are ignored.
- The hand sends `hello` within 10 s, and the mind sends nothing until it
  has settled it. A newer connection for a mind and hand replaces the older.
- The hand sends the text `ping` once connected and every 20 s, beside its
  messages, and the host answers `pong`. Either end drops a connection that has
  been silent for 60 s. A WebSocket ping does as well, but on Cloudflare, where
  the mind does not see it: a hand that sends no other is
  [listed long after it vanished](cloudflare.md#limits).

## Messages

| From | Message | Means |
| --- | --- | --- |
| hand | `hello` | First on every connection: who it is, and where it stands. |
| hand | `result` `{"id", "output"}`, `{"id", "output", "media"}` or `{"id", "error"}` | A call finished. `output` is any JSON; `media`, images it returned, below; `error` a string. `"media": null` is no media, and `"output": null` beside an `error` is that error. |
| hand | `refused` `{"id", "reason"}` | A call not above `lastId`, not started. The mind never sends such a call, so the host closes with 4000. |
| mind | `call` `{"id", "capability", "operation", "input"}` | Do one thing. A hand gets one call at a time: one a mind runs in the background holds its hand until it ends. |
| mind | `cancel` `{"id"}` | Stop a running call. Its result follows, as an error. |
| mind | `ack` `{"ids"}` | These results are stored: forget them. |

| `hello` field | |
| --- | --- |
| `hand` | Its name in the mind: 1 to 64 ASCII letters, digits, `-`, `_` or `.`, starting with a letter or digit. |
| `boot` | Random per hand process. A new one says the hand remembers no earlier call. |
| `lastId` | The highest call id it has read, or 0. The mind numbers its next call above it, so it is no higher than 2^53 - 1, or than a call this mind made. |
| `running` | The ids of the calls still running. |
| `held` | The results not yet acked, each as in `result`, oldest first. |
| `capabilities` | What it can do, below. A later hello's capabilities replace the earlier ones from the mind's next step. |

```json
{"type":"hello","hand":"dice","boot":"9f3c2a…","lastId":0,"running":[],"held":[],
 "capabilities":[{"name":"dice","operations":[{"name":"roll","description":"Roll dice.",
   "input":{"type":"object","properties":{"count":{"type":"integer"}},"required":["count"]}}]}]}
{"type":"call","id":43,"capability":"dice","operation":"roll","input":{"count":3}}
{"type":"result","id":43,"output":{"rolls":[6,5,6],"total":17}}
```

Each operation becomes a tool the model can call, its `description` and
its `input` both required. `input` is a JSON Schema, which must not have a
`hand` property: the mind adds its own.

The tool is named after the operation, or `<capability>_<operation>` where
that name is taken. The mind accepts any string for either name and sends it
to the model's API as it is. Keep to what the APIs allow: ASCII letters,
digits, `_` and `-`, at most 64 for OpenAI's and 128 for Claude's.

The least a hand can do is the above: a fresh `boot`, `lastId` 0, empty
lists, and a result for each call. Run again, it has a new boot, so the
mind records the calls it left unfinished as unknown.

## Images

A hand can return images alongside `output`. For example,
[the card hand](../examples/image-hand) sends a picture with each draw.

```json
{"type":"result","id":44,"output":{"drawn":true},
 "media":[{"mediaType":"image/png","width":96,"height":64,"data":"iVBORw0KGgo…"}]}
```

| `media` item field | |
| --- | --- |
| `mediaType` | `image/png`, `image/jpeg` or `image/webp`. |
| `width`, `height` | Actual dimensions in pixels, each from 1 through 8000. |
| `data` | Standard padded base64, at most 4 MiB encoded per image. |

A result may carry up to four images. The whole message must still fit
the [frame limit](#delivery), including when sent again in `hello.held`.
The mind checks the type and dimensions against the image header. If the
count, shape, encoding or header is invalid, it stores an error for that
call and acknowledges it as usual: `media` that is not a list, or an item
missing a field, with a `width` of `96.0` or `-2`, or a `data` of `null`,
fails only its own call. The same applies on reconnect, to a result held in
a hello. Media beside an `error` is dropped, and the error stored.

The hand should resize images for its model. For context accounting the
mind estimates `width × height / 750` tokens after scaling the longer
edge down to at most 1568 pixels. It sends the original bytes.

The history keeps each image. The model sees a note such as
`[image left out: 96×64 png]` for images outside its window. A summary
uses text alone. If the model's API refuses what a request with images
holds (400, 413, 415 or 422), later requests omit those images so a
rejected image cannot keep the mind from continuing: the mind asks again
at once without them. Other failures keep them.

## Delivery

![A hand says hello with the last id it read. The mind stores each call before it sends it, one call at a time to a hand, and acks each result once stored. The connection drops while call 42 runs; the next hello carries its held result.](images/protocol.svg)

- **At most once.** The mind stores a call before sending it, under ids
  that only grow across all its hands. A hand starts a call only above
  `lastId`.
- **At least once.** The hand sends a result when its call ends, and
  repeats it in every hello until acked. The mind stores the first result
  from the hand it sent the call to.
- **Calls outlive connections.** A dropped connection stops nothing: the
  hand dials again. mensor's hands wait 100 ms, doubling to 5 s, jittered.
- **Retention.** One message is at most 17 MiB: four images at their 4 MiB
  limit, and 1 MiB for the rest. A longer one ends the connection, with no
  close code. mensor's hands hold 17 MiB less 64 KiB of
  results, images included, and drop the oldest past that,
  which then settle as unknown. A result with images is held and sent
  again like any other, `media` and all.
- **Depth.** An `output` nests at most 100 levels of arrays and objects: a
  deeper one is stored as an error for its call, and mensor's hands send
  that error themselves. An operation's `input` nests no deeper either, or
  the hello is closed with 4000, as is a message too deep to read at all.

## Settling a hello

A hello settles each call the mind sent that hand with no outcome yet:

| If | The mind |
| --- | --- |
| the `boot` differs from the last one stored for this hand | records every such call as unknown, and sends none again |
| the call is in `held` | takes that result |
| it is in `running` | waits for its result, or cancels it if the turn was interrupted meanwhile |
| its id is above `lastId` | sends it again under the same id, or records it as not run if, since it was made, the turn was interrupted or a prompt steered it |
| otherwise: read, and gone | records it as unknown |

The first row that matches decides. A call the mind ran in the background
is settled the same way, but an interrupt ends it at once, as unknown. Then the mind acks every id in `held`, and
cancels every id in `running` it no longer waits on, such as one it let
go while the hand was away.
The model is told an unknown call may have run, and to check before
running it again. A call to a hand that is away waits, unsent, for its
hello.

## Minds and names

A hello to a mind the host knows joins it, a new hand or a returning one.
A hello to an unknown name with no `.`, of at most 55 bytes, starts that
mind with an empty history. Anything else is closed with a code below.

**Forks.** A mind makes its children by asking a hand to clone itself:

```json
{"type":"call","id":44,"capability":"clone","operation":"clone",
 "input":{"into":[{"mind":"m.d3342iuj","hand":"a1"},{"mind":"m.ckj6ldqi","hand":"a1"}]}}
```

The hand copies itself once per target, all or none, and each copy says
hello to its mind. Its output names them, as
`{"clones":[{"mind","hand","dir"}]}`: the mind tells whoever gets a copy
the directory it is in, if `dir` says one. On success the host makes each
child, sharing the history up to the call, and only then stores the fork. A `spawn` makes
children the same way, but they share none of it: each starts with its
prompt alone. Either way a child numbers its calls above the clone call,
so a copy that remembers what its original read reads them as new. A
child's name is its root's, a `.` and a code: 64 bytes at most. A `clone`
into the hand's own mind is `clone_hand`.

**Made `from`.** A mind made with `PUT` and `from` keeps one of the other
mind's hands, whose hello settles as any other. Its call ids start above
every one the other mind issued, so a hand restored from later reads them
as new.

## Close codes

| Code | Why | The hand |
| --- | --- | --- |
| 4000 | It broke the protocol: no hello in 10 s, a second hello, a `refused`, an `input` with `hand`, an unknown message, or a message that is not the JSON shown here. That includes a result with neither `output` nor `error` (`{"id"}` alone), and one with `output` beside an `error` that is not `null` | ends |
| 4001 | Its mind is a fork's child not made yet | dials again, for up to 2 minutes |
| 4002 | A newer connection has this mind and hand, or the hand is named `local`, which a mind on Cloudflare has of its own | ends |
| 4003 | Its mind released it, or ended, deleted since or not: no hand of its name joins it again | ends |
| 4004 | A new mind's name is over 55 bytes, or has a `.` where no mind forks, as on Cloudflare | ends |

A hand whose token is for another mind gets 403 as it dials, which ends it. A
connection whose token expires or is revoked is closed with 1008. The hand dials again,
as after any other code, and gets 401, which ends it.
