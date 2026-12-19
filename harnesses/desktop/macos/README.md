# macOS desktop adapter

The Rust `desktop-harness` daemon runs on Linux. Its macOS backend uses a
private, long-lived byte stream to a Swift process in a logged-in macOS
session. The Swift process uses AppKit, Accessibility, ScreenCaptureKit
and Core Graphics. It opens no network listener. Mensor's model and
credentials stay on the controller.

## Set up

1. On a Mac with the Command Line Tools, copy this directory and run
   `./macos/build.sh ./out`. The script tests without capturing the display
   or sending input, then builds `out/desktop-macos` for the local architecture
   and macOS 14 or later. Install it at a stable path inside the target VM
   with mode 0700. The guest needs no compiler.
2. Build the controller with `cargo build --locked --profile harness -p desktop-harness`
   on Linux. Install `desktop-harness` in a private directory with a sibling
   executable named `desktop-macos`. This sibling is the operator's transport.
   Use a fixed destination, authenticated service and path. Do not allocate
   a terminal, echo input or write diagnostics on stdout.
3. Set an absolute `screen_lock` or `XDG_RUNTIME_DIR` on the controller.
   Use a separate controller directory and a common lock path for all
   sessions targeting a given display. Locks do not coordinate separate
   controllers or physical input.

For example, a transport to a guest with a pinned SSH host alias and
dedicated account can be as small as the following.

```sh
#!/bin/sh
exec /usr/bin/ssh -T -o BatchMode=yes -o StrictHostKeyChecking=yes mac-lab \
  'exec "$HOME/.local/bin/desktop-macos"'
```

The executable is trusted installation code. The agent cannot select
its path or SSH destination. Keep the transport and daemon outside any
agent-writable directory. Start with a non-interactive permission check.

```sh
./desktop-harness --dir ./inspect --json --policy '{"backend":"macos","read_only":true,"no_images":true}' status
./desktop-harness --dir ./inspect --json state
./desktop-harness --dir ./inspect stop
```

A new session can explicitly allow a small set of installed bundle IDs.

```sh
./desktop-harness --dir ./text --json --policy '{"backend":"macos","launch":["com.apple.TextEdit"],"auto_observe":true}' apps
./desktop-harness --dir ./text --json launch --app com.apple.TextEdit
./desktop-harness --dir ./text --json state
./desktop-harness --dir ./text stop
```

## Capabilities and limits

- `status` uses non-prompting permission checks. `state` and `windows` list
  on-screen application windows. Titles may be absent without Screen
  Recording. `focus` requires a previously listed single-window app.
  `close` accepts only closeable IDs from the latest window list. It rechecks
  the exact window and presses its native close control. A pending close
  stops the batch. The helper never responds to a save dialog on its own.
  `wait` observes the foreground window or a literal title or accessible label.
- `launch` and `navigate` use installed bundle IDs from `apps` and the
  configured launch policy. Navigation submits a URL once. Verify the
  result separately. The launch list does not restrict visible windows.
- `look`, `activate` and `type` need Accessibility. The helper skips secure
  fields, avoids editable values, and rechecks control identity and the
  focused window before acting. Boundaries on tree size and time can
  truncate the returned controls.
- `screenshot` requires Screen Recording and one active display. `click`,
  `move`, `scroll`, `page`, `key` and single-line `insert` require screenshot
  and input permissions. A frame is single-use. Raw input checks the rendered
  image and foreground app. Mouse actions on an empty desktop require a stable
  regular app owner. Keyboard input also needs a stable focused
  accessibility element. A blinking caret or animation can invalidate the
  frame. `primary` maps to Command. Chords use US physical key positions.
- Approve permissions only in the intended macOS session. If access is
  missing, check Privacy & Security in the guest, then restart the helper
  with `release`. The adapter never approves a permission dialog.
- A separate viewer process can send a single setup line
  `{"policy":{"backend":"macos","read_only":true},"preview":true}` and
  keep stdin open. It receives length-prefixed JPEGs (four-byte big-endian
  size), with a zero length heartbeat on static content. Closing stdin ends
  the preview. The stream never accepts commands or creates input frames.
- The initial backend does not implement drag, the separate
  shortcut operation, browser document extraction, terminal text, media
  controls, AT-SPI app restrictions or Linux motion tolerances. Use `key`
  with a current frame for chords. Unsupported requests are refused.
