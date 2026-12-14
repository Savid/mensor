# Security

What mensor keeps from the commands a model runs, and who may reach a mind.

## Commands

A hand is not a sandbox: a command reaches whatever the hand's process can,
so confine the hand. `mensor run` puts commands beside the model's key;
elsewhere run the host and each hand apart, or in containers as
[examples/docker](../examples/docker) does.

Commands start without the host's token, model keys or the store's URL. On
Linux every mensor process makes itself non-dumpable as it starts, so its
user's other processes, commands included, can neither read its
`/proc/<pid>/environ` and memory nor attach a debugger to it. A hand's jobs
die with it. Still open:

- a process of the same user already running, which can catch a binary as
  it starts;
- jobs left by a hand killed with SIGKILL;
- root with `CAP_SYS_PTRACE`, and macOS, where a process can read its
  user's other processes' environments;
- whatever holds the variables around mensor: a shell script, an init such
  as tini, a `docker exec` shell.

## The browser

The `browser` capability's Chromium runs as the hand's user, in a process
group the hand kills when it ends, with the hand's environment less the
same credentials commands lose. It speaks CDP on a pipe, so it opens no
port another process could drive. Its own sandbox is on unless a
`--browser-arg` turns it off; a container must allow the user namespaces it
needs (see the browser hand in the kit that runs one) rather than pass
`--no-sandbox`.

`--browser-allow` holds each document the browser loads, in every tab and
frame, redirects and links a page follows included, until its host is
checked, and fails it if the host is not listed. It does not check a page's
own requests, such as `fetch()` or images: a page on an allowed host can
still send what it holds anywhere. A tab whose requests cannot be held is
closed before it runs. Hosts are compared as the browser writes them, so
`user@host`, ports and `\` tricks do not pass.

`eval` is off unless `--browser-eval`: it runs whatever JavaScript the
model writes, in whatever page is open, signed in or not. A kept profile
(`--browser-profile`) keeps sign-ins for every later mind that reaches this
hand; leave it unset for a fresh profile each start.

## Tokens

With `MENSOR_TOKEN` set, every request needs `Authorization: Bearer <token>`,
and a hand sends its own `MENSOR_TOKEN`. The host's reaches every mind;
give a mind's hands one for it alone:

```bash
hand_token="$(mensor token --mind m)"   # MENSOR_TOKEN holds the host's
MENSOR_TOKEN="$hand_token" mensor hand --mind m --hand a1 --url wss://mensor.example/v1/attach
```

A token is as strong as a shell on every hand of the minds it reaches: it
can prompt them. A token for `m`:

- reaches `m` and all its children: it can prompt and interrupt them,
  release their hands, read their histories, and connect as any of their
  hands, replacing it;
- gets 403 for any other mind, and a hand that uses it for one is closed
  with 4006. `GET /v1/minds` lists only `m`'s, and `PUT` may make a mind `from` only one it reaches;
- is stored nowhere: a new `MENSOR_TOKEN` ends them all;
- separates only hands run as another user or machine: a hand of the
  host's user can read its store;
- belongs outside a hand's directory, where the model reads.

## Without a token

The host trusts every process on its machine. It listens only on loopback
and answers 403 to a `Host` that is not `localhost` or a loopback address,
or an `Origin` that is sent and is not, so a web page can't reach it by DNS
rebinding. It answers 403 too to a request a browser marks
`Sec-Fetch-Site: cross-site`, which a page makes with no `Origin` when it
loads an image.

An image a hand returned is served with `X-Content-Type-Options: nosniff`,
`Content-Security-Policy: sandbox` and `Cross-Origin-Resource-Policy:
same-origin`, so a browser shows it as the image it is and never as a page,
and no other site's page shows it.

Off loopback, set `MENSOR_TOKEN`, put TLS in front, and have hands dial
`wss://`. A Postgres store is reached over TLS unless its URL says
`sslmode=disable`: see [postgres.md](postgres.md).
