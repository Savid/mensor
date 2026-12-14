# mensor-hand-host

A hand on a machine: the driver, the dial, and the capabilities that touch
the machine.

- A hand dials through a `Dial`, which returns a `Link`. `WebSocket` dials
  over a network, and `crates/mensor/src/local.rs` in memory.
- `clone` (`src/capabilities/clone.rs`) is never shown to the model. It
  makes every copy or none, under a `.part` name until the copy is whole.
- `Commands` runs each command in a process group of its own, and kills
  every group it started when its last copy is dropped, which is when its
  hand ends. What a command leaves running outlives its call, never its
  hand.
- `screen` (`src/capabilities/screen/`) is three layers: a `Device` reads
  and works a screen (`Android`, through `/system/bin`, behind a `Run` that
  tests fake), a `Guard` around a `Device` is the policy (allow and deny
  lists, and what may show their messages), and `Screen` is what the
  model is offered, one operation at a time. A policy belongs in the
  `Guard`, never in an operation. Every action answers with the view it
  led to.
- The `Guard` fails closed: a window list it cannot read is refused, a
  window that does not say it is hidden counts as shown, and what is in
  front is checked again after every read of the screen. Window titles
  are an app's to choose, newlines and all: `window.rs` trusts no line a
  title could forge without a check that catches it.
- `browser` (`src/capabilities/browser/`) speaks CDP through its own small
  client (`cdp.rs`): each method it uses is a struct in `methods.rs` with
  its answer, and no other. The full generated protocol of chromiumoxide
  and its forks is far larger than what is used. It starts Chromium with
  `--remote-debugging-pipe` through FIFOs and `sh`, since giving a child
  fds 3 and 4 directly would take `unsafe`.
- The browser's allow list and private-network block are enforced by the
  browser, never only by checking what the model asks for: `Fetch` on
  every page, frame and worker target, each set up, with auto-attach for
  what it starts, before it runs, and a proxy setting for what `Fetch`
  never sees (web sockets). A target that cannot be set up is never run.
- Anything a page chooses (title, URL, text) is cut short in the header and
  below the untrusted-content line, never above it.
- The browser's tests against a real Chromium run only with `CHROMIUM_BIN`
  set.
