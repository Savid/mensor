# macOS desktop adapter

The Rust `desktop-harness` daemon runs on Linux. Its macOS backend uses a
private, long-lived byte stream to a Swift process in a logged-in macOS
session. The Swift process uses AppKit, Accessibility, ScreenCaptureKit
and Core Graphics. It opens no network listener. Mensor's model and
credentials stay on the controller.

## Set up

1. On a Mac with the Command Line Tools, run `make test-macos` from the
   workspace root. It runs display-free checks and builds
   `target/macos/desktop-macos` for the local architecture and macOS 14 or
   later. The default signature is ad hoc for tests. For a persistent guest,
   set `CODESIGN_IDENTITY` to a stable signing identity before building.
   Install the signed binary at a fixed path with mode 0700.
2. Run the helper in the logged-in user's GUI session. Prefer a dedicated
   per-user LaunchAgent in the guest that owns an authenticated transport
   and starts one helper per connection. The operator supplies this service.
   Grant only the necessary permissions to its verified identity. Check the
   [responsible process](https://developer.apple.com/forums/thread/678819)
   displayed by macOS after installation and updates.
3. Build the Linux controller with
   `cargo build --locked --profile harness -p desktop-harness`. Place an
   executable named `desktop-macos` beside the resolved `desktop-harness`
   binary. A symlink to the controller does not move this lookup. This
   sibling is the operator's fixed transport to the guest service. Protect
   both binaries from modification by the agent. Forward stdin and stdout
   unchanged, without a terminal. Keep credentials out of stderr, which
   can reach the daemon log.
4. Set an absolute `screen_lock` or `XDG_RUNTIME_DIR` on the controller.
   Use a common lock path for all sessions targeting a given display.
   Locks do not coordinate separate controllers or physical input.

**SSH permissions.** Starting the helper directly from an SSH shell can
put it outside the desktop session. macOS may attribute Accessibility or
Screen Recording to `sshd-keygen-wrapper`. Approving the SSH service can
extend that access to other SSH sessions. File permissions on the helper
cannot limit such a grant. If using SSH, tunnel to the dedicated guest
service instead. Start with a non-interactive permission check.

```sh
./desktop-harness --dir ./inspect --json --policy '{"backend":"macos","read_only":true,"no_images":true}' status
./desktop-harness --dir ./inspect --json state
./desktop-harness --dir ./inspect stop
```

A new session can limit bundle IDs accepted by `launch` and `navigate`.
This list is **not an application sandbox**. Clicks can target the Dock,
menus or another window. Raw input can start a terminal and run commands.
Use a disposable guest and `read_only` for observation-only access.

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
  stops the batch. When Screen Recording is unavailable and the title is
  missing, the helper requires a unique AX window with matching process and
  bounds and rechecks its close button. It leaves save dialogs open.
  `wait` checks for a literal match in the title, accessible controls or
  visible document. Without text it reports activity, including an unrelated
  screen update. An activity signal alone never verifies an action.
  Waits and inserts have a 15-second per-request budget. Capture probes
  have a two-second limit within it. The helper watchdog is 21 seconds.
  A timed-out AX press returns `bound` with `confirmed: false` and an
  automatic observation when enabled. Inspect the result before retrying.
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
  image and foreground app. For pointer input, the helper also compares the
  ordered WindowServer layers covering the target point with the layers from
  the original frame. Changes in owner, window ID, level or bounds invalidate
  the target. Above 512 layers, pointer input is refused. A pre-existing
  transparent overlay or one absent from WindowServer metadata can still
  intercept a click. Mouse actions on an empty desktop require a stable
  regular app owner. Keyboard input also needs a stable focused
  accessibility element. A blinking caret or animation can invalidate the
  frame. With `allow_motion`, only wheel scrolling in the same foreground
  window tolerates up to 0.5% changed pixels. The square extending 32
  image pixels each way from the pointer must stay identical. Clicks, keys, page keys
  and typing still require an exact frame. `primary` maps to Command. Chords use US physical key positions.
  The focused element is a precondition. macOS can intercept global
  shortcuts before an app receives them. The helper excludes the standard
  logout, lock and Force Quit chords. Global shortcuts such as Command-Tab
  and Command-Space and user remappings remain possible. A double-click rechecks the target before its second
  click. Scrolling moves the pointer to the requested point first.
  Inserts preserve whole characters in events of up to 16 UTF-16 units.
  An oversized character stops the request before typing. On interruption,
  `characters_sent` counts posted characters and `submitted` reports Return.
  Neither proves the app accepted the text. If the deadline leaves no
  time for automatic capture, the result includes `capture_skipped: "deadline"`.
  A failed capture attempt uses `capture_failed: true` instead.
- Approve permissions only in the intended macOS session. If access is
  missing, check Privacy & Security in the guest, then restart the helper
  with `release`. A recognised macOS consent or authentication window on
  any layer stops actions with `guard` and `human_action_required`, even
  when an app behind it has focus. Previous targets are discarded. Only
  a human should answer. This uses observable system window owners and
  cannot identify every in-app prompt or prevent races with new windows.
  Raw input can run commands in a terminal. Use an isolated guest.
- The initial backend does not implement drag, the separate
  shortcut operation, browser tab management, terminal text, media
  controls, AT-SPI app restrictions or Linux target checks. Use `key`
  with a current frame for chords. Unsupported requests are refused.
