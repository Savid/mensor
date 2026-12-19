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
  on-screen application windows separately from `running_apps` (regular GUI
  processes, including apps with no windows). `frontmost_app` can be set
  even with no focused window. When available, `menu_bar`, `menu_bounds`
  (screen points), `dialog` and `focused_role` describe the native UI.
  Titles may be absent without Screen Recording. `focus` requires a previously listed single-window app.
  `close` accepts only closeable IDs from the latest window list. It rechecks
  the exact window and presses its native close control. A pending close
  stops the batch. The helper never responds to a save dialog on its own.
  `wait` checks for a literal match in the title, accessible controls or
  visible document. Without text it reports activity, including an unrelated
  screen update. An activity signal alone never verifies an action.
- `launch` and `navigate` use installed bundle IDs from `apps` and the
  configured launch policy. An exact ID takes precedence. A case-insensitive
  name or ID must identify exactly one permitted app. Navigation submits
  a URL once. With
  `auto_observe`, `url_matched` means the focused document reported the
  requested URL and was no longer busy. An empty root path matches "/".
  Queries, fragments and non-root paths must still match exactly. An error page can also
  match. Redirects may remain `submitted`. The launch list does not
  restrict visible windows.
- `browser_state` reads one focused HTTP(S) web area using Accessibility.
  It returns visible headings, static text and up to 64 links. It omits
  URL queries and fragments from the reply. `no_images` suppresses page
  text and headings. A busy or incomplete scan offers no link actions.
  `activate` rechecks the window, document, URL, label, destination,
  geometry and accessibility hit at the visible link before pressing it.
  Visibility is probed at the centre and inset edges of the clipped link.
  An unverified or fully covered link has no action. The helper presses
  the native element only. In automatic observation mode, `browser_state`
  briefly rechecks a closing dialog. A persistent dialog returns
  `dialog_present` with no links. An action never waits through a dialog.
  `look` exposes the surrounding native controls separately.
- In `auto_observe` sessions the helper listens for foreground and AX
  notifications between operations. With image permission it also compares
  fingerprints of reduced screen frames without audio or cursor capture.
  It retains a change counter and the last fingerprint. It sends no
  unsolicited model requests. Action results report `workspace_changes`
  for processes, visible windows and focus. `pixels_changed` compares a
  supplied frame with a same-size capture after input when available. A
  disappearing window can be minimised or hidden. An empty change list
  says nothing about effects outside this observation. Release or idle expiry ends observation.
  An explicit wait can recheck state when applications omit notifications.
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
  frame. With `allow_motion`, only wheel scrolling in the same foreground
  window tolerates up to 0.5% changed pixels. A 32-pixel radius around
  the pointer must stay identical on both axes. Clicks, keys, page keys
  and typing still require an exact frame. `primary` maps to Command. Chords use US physical key positions.
  Click results include the actual button and click count flag. After two
  cycles where the same click switches to a different window and the
  harness closes it, an identical third click returns `bound` without
  input. A different gesture or a new lease clears that history.
- Approve permissions only in the intended macOS session. If access is
  missing, check Privacy & Security in the guest, then restart the helper
  with `release`. A recognised macOS consent or authentication window on
  any layer stops actions with `guard` and `human_action_required`, even
  when an app behind it has focus. Previous targets are discarded. Only
  a human should answer. This uses observable system window owners and
  cannot identify every in-app prompt or prevent races with new windows.
  Raw input can run commands in a terminal. Use an isolated guest.
- A separate viewer process can send a single setup line
  `{"policy":{"backend":"macos","read_only":true},"preview":true}` and
  keep stdin open. It receives length-prefixed JPEGs (four-byte big-endian
  size), with a zero length heartbeat on static content. Closing stdin ends
  the preview. The stream never accepts commands or creates input frames.
- The initial backend does not implement drag, the separate
  shortcut operation, browser tab management, terminal text, media
  controls, AT-SPI app restrictions or Linux target checks. Use `key`
  with a current frame for chords. Unsupported requests are refused.
