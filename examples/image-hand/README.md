# A hand that returns images

[`hand.py`](hand.py) deals cards for a mind. Each card is a picture of two
colours, sent as an image with its result (the `media` of
[the protocol](../../docs/protocol.md#images)). The model is told only that
it drew a card, so to name the colours it has to look. The hand prints what
it drew, to check the answer against.

Start a host with a model that reads images, as in the
[quick start](../../README.md#quick-start), then the hand, and prompt its mind
from another shell:

```bash
uv run examples/image-hand/hand.py --mind m --hand cards
curl -s -X POST 127.0.0.1:7878/v1/minds/m/prompt -H 'content-type: application/json' \
  -d '{"text":"Draw a card and tell me its two colours, left then right."}'
curl -s 127.0.0.1:7878/v1/minds/m   # once it is idle, its report is the answer
```

```
cards said hello to m
1 drew red | blue
```

The mind's history describes the picture, its type, size, length and
SHA-256, and `GET /v1/minds/m/media/{at}/0` serves its bytes, `at` being
the index of the outcome that carries it. For a model behind a server that
drops images in a tool's result, start the host with `--tool-images user`.
