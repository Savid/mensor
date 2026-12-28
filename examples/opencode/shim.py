# /// script
# requires-python = ">=3.11"
# dependencies = ["aiohttp>=3.9"]
# ///
"""opencode as a hand of a mind. A demo: do not run it for real.

The shim starts opencode, which takes it for its model, as opencode.json
says, on a port of this run's own. On opencode's first request
the shim joins the mind as a hand whose tools are opencode's. It answers each
request with the next call the mind sends, as a tool call, and passes the tool
result in opencode's next request back to the mind. When opencode or the
mind's connection ends, so does the shim.
"""

import argparse
import asyncio
import json
import os
import pathlib
import secrets
import signal

import aiohttp
from aiohttp import web

tools = asyncio.Queue()  # opencode's tools, from its first request
calls = asyncio.Queue()  # calls from the mind, not yet given to opencode
running = {}  # tool call id -> the mind's call id
mind = None  # the WebSocket to the mind


async def join():
    """Join the mind once opencode has said its tools, and take its calls until it ends."""
    global mind
    operations = [
        {
            "name": tool["function"]["name"],
            "description": tool["function"].get("description", ""),
            "input": tool["function"]["parameters"],
        }
        for tool in await tools.get()
    ]
    hello = {
        "type": "hello",
        "hand": args.hand,
        "boot": secrets.token_hex(8),
        "lastId": 0,
        "running": [],
        "held": [],
        "capabilities": [{"name": "opencode", "operations": operations}],
    }
    token = os.environ.get("MENSOR_TOKEN")
    headers = {"Authorization": f"Bearer {token}"} if token else {}
    async with (
        aiohttp.ClientSession(headers=headers) as session,
        session.ws_connect(f"{args.url}/v1/minds/{args.mind}/attach", heartbeat=20) as mind,
    ):
        await mind.send_json(hello)
        print(f"{args.hand} joined {args.mind} with", ", ".join(op["name"] for op in operations))
        pings = asyncio.create_task(ping())
        async for frame in mind:
            if frame.type != aiohttp.WSMsgType.TEXT:
                break  # the host went silent
            if frame.data == "pong":
                continue
            message = json.loads(frame.data)
            if message["type"] == "call":
                print(f"call {message['id']}: {message['operation']} {json.dumps(message['input'])[:100]}")
                await calls.put(message)
        pings.cancel()
        print("the connection to the mind ended:", mind.close_code)


async def ping():
    """The protocol's own ping, a text, which a mind on Cloudflare needs."""
    while True:
        await mind.send_str("ping")
        await asyncio.sleep(20)


@web.middleware
async def here_only(request, handler):
    """As mensor's host with no token: a loopback Host, and no browser's Origin."""
    host = request.host.rsplit(":", 1)[0].strip("[]")
    if host not in ("localhost", "127.0.0.1", "::1") or "Origin" in request.headers:
        raise web.HTTPForbidden(text="this model serves only its own machine")
    return await handler(request)


async def completions(request):
    body = await request.json()
    reply = web.StreamResponse(headers={"Content-Type": "text/event-stream"})
    await reply.prepare(request)
    if not body.get("tools"):
        # opencode asks its model for a session title too.
        return await answer(reply, {"content": "a mensor hand"}, "stop")
    if mind is None:
        await tools.put(body["tools"])

    # Every request carries the whole conversation: pass on the new results.
    for message in body["messages"]:
        if message["role"] == "tool" and message["tool_call_id"] in running:
            id = running.pop(message["tool_call_id"])
            print(f"result {id}: {message['content'][:100]!r}")
            await mind.send_json({"type": "result", "id": id, "output": message["content"]})

    # Hold the request open until the mind has a call for this hand.
    while True:
        try:
            call = await asyncio.wait_for(calls.get(), 10)
            break
        except TimeoutError:
            await reply.write(b": waiting for the mind\n\n")
    running[f"call_{call['id']}"] = call["id"]
    tool_call = {
        "index": 0,
        "id": f"call_{call['id']}",
        "type": "function",
        "function": {"name": call["operation"], "arguments": json.dumps(call["input"])},
    }
    return await answer(reply, {"tool_calls": [tool_call]}, "tool_calls")


async def answer(reply, delta, finish):
    """Stream one message, saying it used almost no tokens, so opencode never compacts."""
    usage = {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2}
    for chunk in (
        {"choices": [{"index": 0, "delta": {"role": "assistant", **delta}}]},
        {"choices": [{"index": 0, "delta": {}, "finish_reason": finish}], "usage": usage},
    ):
        await reply.write(f"data: {json.dumps(chunk)}\n\n".encode())
    await reply.write(b"data: [DONE]\n\n")
    return reply


async def main():
    app = web.Application(client_max_size=64 * 2**20, middlewares=[here_only])
    app.router.add_post("/v1/chat/completions", completions)
    runner = web.AppRunner(app, handler_cancellation=True)  # a request opencode drops takes no call
    await runner.setup()
    await web.TCPSite(runner, "127.0.0.1", 0).start()
    opencode = await asyncio.create_subprocess_exec(
        *("opencode", "run", "--standalone", "You are a hand."),
        cwd=args.dir,
        stdin=asyncio.subprocess.DEVNULL,
        # Only these, to keep your credentials out of the commands' environment.
        env={
            "PATH": os.environ["PATH"],
            "HOME": os.environ["HOME"],
            "OPENCODE_CONFIG": str(pathlib.Path(__file__).resolve().with_name("opencode.json")),
            "OPENCODE_DISABLE_PROJECT_CONFIG": "1",  # the mind could write one, and allow itself more
            "SHIM_PORT": str(runner.addresses[0][1]),
        },
    )
    asyncio.get_running_loop().add_signal_handler(signal.SIGTERM, opencode.terminate)
    hand = asyncio.create_task(join())
    ended = asyncio.create_task(opencode.wait())
    await asyncio.wait({hand, ended}, return_when=asyncio.FIRST_COMPLETED)
    if ended.done():
        print("opencode ended:", opencode.returncode)
    else:
        opencode.terminate()
        await hand  # raises why it could not join


parser = argparse.ArgumentParser(description="opencode as a hand of a mind: a demo.")
parser.add_argument("--url", default="ws://127.0.0.1:7878", help="the mind's host")
parser.add_argument("--mind", required=True, help="the mind to join")
parser.add_argument("--hand", required=True, help="this hand's name in its mind")
parser.add_argument("--dir", default=".", help="where opencode works")
args = parser.parse_args()
asyncio.run(main())
