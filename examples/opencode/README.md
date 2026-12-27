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
```

```
opencode joined m with edit, glob, grep, read, shell, skill, webfetch, write, execute
call 1: write {"path": "fib.py", "content": "a, b = 0, 1\nfor _ in range(10):\n    print(a)\n    a, b = b, a + b\n"}
result 1: 'Created file successfully: fib.py'
```

[`opencode.json`](opencode.json) makes the shim opencode's model. Its
`permissions` are opencode's own: a tool denied there is never offered to the
mind, and a rule such as
`{"action": "shell", "resource": "git push *", "effect": "deny"}` refuses a
call. Denied already are `subagent`, which would be a second conversation,
`question`, which nobody is there to answer, and `websearch`, which needs a
provider chosen first.

The mind gains what mensor's own hand lacks, such as `webfetch`, which reads
a page as Markdown. opencode is given only `PATH` and `HOME`, which keeps your
credentials from the commands. The shim, like a host with no token, answers
only a loopback `Host` and no browser `Origin`.

Left out: opencode's system prompt (the mind finds its way with `shell` and
`glob`), cancelling a call, what a `shell` in opencode's background says when it
ends, and holding a result for a later hello, so a call running when the shim
or opencode stops is unknown.
