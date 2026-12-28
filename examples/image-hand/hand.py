# /// script
# requires-python = ">=3.11"
# dependencies = ["websockets>=14"]
# ///
"""A hand that returns images: it deals cards, each a picture of two colours.

The model is told only that it drew a card, and has to look at the picture
to say which colours are on it. The hand prints them, so you can check. It
speaks docs/protocol.md and nothing more, as examples/own-hand does: it does
not dial again, nor hold a result for a later hello.
"""

import argparse
import asyncio
import base64
import json
import os
import random
import secrets
import struct
import zlib

from websockets.asyncio.client import connect
from websockets.exceptions import ConnectionClosed

COLOURS = {
    "red": (220, 30, 30),
    "green": (30, 170, 60),
    "blue": (30, 60, 220),
    "yellow": (240, 210, 30),
    "black": (0, 0, 0),
    "white": (255, 255, 255),
}

CARDS = {
    "name": "cards",
    "operations": [
        {
            "name": "draw",
            "description": "Draw a card. The card is a picture, returned as an image.",
            "input": {"type": "object", "properties": {}},
        }
    ],
}

WIDTH, HEIGHT = 96, 64


def png(left, right):
    """A picture of two halves, `left` and `right`, as PNG bytes."""
    row = b"".join(bytes(left if x < WIDTH // 2 else right) for x in range(WIDTH))
    raw = b"".join(b"\0" + row for _ in range(HEIGHT))

    def chunk(kind, data):
        body = kind + data
        return struct.pack(">I", len(data)) + body + struct.pack(">I", zlib.crc32(body))

    header = struct.pack(">IIBBBBB", WIDTH, HEIGHT, 8, 2, 0, 0, 0)
    return b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", header) + chunk(b"IDAT", zlib.compress(raw)) + chunk(b"IEND", b"")


def run(call):
    if (call["capability"], call["operation"]) != ("cards", "draw"):
        raise ValueError(f"this hand cannot {call['capability']}.{call['operation']}")
    left, right = random.sample(sorted(COLOURS), 2)
    image = {
        "mediaType": "image/png",
        "width": WIDTH,
        "height": HEIGHT,
        "data": base64.b64encode(png(COLOURS[left], COLOURS[right])).decode(),
    }
    return {"drawn": True}, [image], f"{left} | {right}"


async def ping(mind):
    """The protocol's own ping, a text, which a mind on Cloudflare needs."""
    while True:
        await mind.send("ping")
        await asyncio.sleep(20)


async def main(args):
    token = os.environ.get("MENSOR_TOKEN")
    headers = {"Authorization": f"Bearer {token}"} if token else {}
    async with connect(f"{args.url}/v1/minds/{args.mind}/attach", additional_headers=headers) as mind:
        hello = {
            "type": "hello",
            "hand": args.hand,
            "boot": secrets.token_hex(8),
            "lastId": 0,
            "running": [],
            "held": [],
            "capabilities": [CARDS],
        }
        await mind.send(json.dumps(hello))
        pings = asyncio.create_task(ping(mind))
        print(f"{args.hand} said hello to {args.mind}")
        try:
            async for frame in mind:
                if frame == "pong":
                    continue
                call = json.loads(frame)
                if call["type"] != "call":
                    continue
                try:
                    output, media, drawn = await asyncio.to_thread(run, call)
                    result = {"type": "result", "id": call["id"], "output": output, "media": media}
                    print(call["id"], "drew", drawn)
                except Exception as error:
                    result = {"type": "result", "id": call["id"], "error": repr(error)}
                    print(call["id"], result["error"])
                await mind.send(json.dumps(result))
        except ConnectionClosed:
            pass
        pings.cancel()
        print("the connection ended:", mind.close_code, mind.close_reason)


parser = argparse.ArgumentParser(description="A hand that deals cards, as images.")
parser.add_argument("--url", default="ws://127.0.0.1:7878", help="the mind's host")
parser.add_argument("--mind", required=True, help="the mind to join")
parser.add_argument("--hand", required=True, help="this hand's name in its mind")
asyncio.run(main(parser.parse_args()))
