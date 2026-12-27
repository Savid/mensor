# opencode as a hand

A demo, for opencode 2. [`shim.py`](shim.py) starts
[opencode](https://opencode.ai) and is its model; the shim joins a mind as a
hand whose tools are opencode's, so the mind drives opencode one tool call at
a time:

| mensor | opencode sees |
| --- | --- |
| the hand's capabilities | the tools in its request |
| a `call` | its model asking for a tool |
| a `result` | the tool's result, in its next request |

[Install opencode](https://opencode.ai/docs/), start a host as in the
[quick start](../../README.md#quick-start), then the shim, and prompt its mind
from another shell:

```bash
mkdir -p /tmp/oc
uv run examples/opencode/shim.py --mind m --hand opencode --dir /tmp/oc
curl -s -X POST 127.0.0.1:7878/v1/minds/m/prompt -H 'content-type: application/json' \
  -d '{"text":"Write fib.py and run it. Then fetch https://example.com and say what it is for."}'
curl -s 127.0.0.1:7878/v1/minds/m   # once it is idle, its report is the answer
```

```
opencode joined m with edit, glob, grep, opencode_worktree_remove, read, shell, webfetch, write
call 1: write {"content": "def fib(n):\n    if n < 2:\n        return n\n    return fib(n-1) + fib(n-2)\n\nprint(
result 1: 'Created file successfully: fib.py'
call 2: shell {"command": "python3 fib.py"}
result 2: '55\n'
```

[`opencode.json`](opencode.json) makes the shim opencode's model. Its
`permissions` are opencode's own, and the last rule that matches decides: the
mind is offered only the tools allowed there (`edit` allows `write` and
`opencode_worktree_remove` too), and
`{"action": "shell", "resource": "git push *", "effect": "deny"}` at the end
refuses such a command. The project's own opencode config is ignored, since
the mind could write one that allows more.

The mind gains what `mensor hand` lacks, such as `webfetch`, which reads a
page as Markdown. opencode is given only `PATH` and `HOME` of your environment,
but its commands run as you: they can read your files, and the shim's
environment, `MENSOR_TOKEN` included, in `/proc`. The shim, like a host with
no token, answers only a loopback `Host` and no browser `Origin`.

Left out: opencode's system prompt (the mind finds its way with `shell` and
`glob`), images, cancelling a call, what a `shell` in opencode's background
says when it ends, and holding a result for a later hello, so a call running
when the shim or opencode stops is unknown.
