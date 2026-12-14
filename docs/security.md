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
group the hand kills when it ends. It gets only the environment a browser
needs (`PATH`, `HOME`, `USER`, `LOGNAME`, `LANG`, `LANGUAGE`, `TZ`, `TMPDIR`,
`LC_*`, `XDG_*`, `FONTCONFIG_*`), never the hand's other variables. It
speaks CDP on a pipe, so it opens no port another process could drive. Its
own sandbox is on unless a `--browser-arg` turns it off; a container must
allow the user namespaces it needs (see the browser hand in the kit that
runs one) rather than pass `--no-sandbox`. A hand that starts a browser
removes the directories of browsers whose hands died without doing so: only
its user's, and never through a link.

Every request the browser makes, of every kind, in every tab, frame of
another site and worker, is held until its host is checked. Each new
target is set up to be held, and to have the frames and workers it starts
set up too, before it runs; one that cannot be is never run. A request is
refused if:

- `--browser-allow` is set and does not name its host;
- or its host is private, unless `--browser-private` is set or
  `--browser-allow` names it: an IP address that is loopback, RFC 1918,
  link-local (cloud metadata), shared or CGNAT (`100.64.0.0/10`, which is
  Tailscale's), IPv6 unique-local or link-local, or an IPv4 address in IPv6;
  `localhost` and the names under it; a name of one label; and names under
  `.local`, `.lan`, `.internal`, `.intranet`, `.home.arpa` and `.ts.net`.

Hosts are compared as the browser writes them, so `user@host`, ports, `\`,
decimal and hex addresses do not pass.

What CDP never holds, the browser is told to refuse itself, through its
proxy settings: web sockets, and connections it would open before it is
asked, which its network prediction, turned off in the profile, would make.
With `--browser-allow`, every host it does not name goes to a proxy that
cannot be reached. Without it, a proxy script sends private hosts there;
Chromium never asks such a script about loopback and link-local hosts, so
a page on a public host can still open a web socket to `127.0.0.1` or
`169.254.169.254`, though no other request. An attached browser
(`--browser-connect`) has its requests held, but not its proxy set.

Checking every request costs little: a page of 200 requests on loopback
took about 80 ms in place of 65 ms.

The private networks are known by the host as written, not by the address
it resolves to: a public name whose DNS answers with a private address
(DNS rebinding) is let through. `--browser-allow` with only public hosts
closes most of that gap, as the page can then reach only names its owner
controls; a container on a network of its own (see the kit's browser hand)
closes the rest.

Downloads are refused unless `--browser-downloads`. Each is saved under its
id in a directory of its own, then moved to its name when it ends; one that
would take the downloads past `--browser-download-max`, or past 100, is
cancelled and removed.

What a page says is data. Each page the model reads starts with a line that
says so, and its title is quoted, but a page can still write words meant to
steer the model: a mind that browses must not trust what it reads there.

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
