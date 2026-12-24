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
./desktop-harness --dir ./text --json --policy '{"backend":"macos","launch":["com.apple.TextEdit"]}' apps
./desktop-harness --dir ./text --json launch --app com.apple.TextEdit
./desktop-harness --dir ./text --json state
./desktop-harness --dir ./text stop
```

Two things stop an unattended Mac. Replacing an ad hoc signed helper loses its
Screen Recording permission, so sign with a stable identity. And macOS 15 and
later ask again, about monthly, whether the program may bypass the private
window picker: until someone answers, every look and action is a `guard`. A managed Mac
can set [`forceBypassScreenCaptureAlert`](https://developer.apple.com/documentation/macos-release-notes/macos-15_1-release-notes).

## What differs from Linux

- **System prompts.** A macOS consent or authentication window, on any layer,
  stops every action with `guard` and `human_action_required`, and drops earlier
  frames and IDs. Only a person should answer it. It is recognised by the owner
  of its window, so a prompt an application draws itself is not.
- **Windows.** `state` lists windows apart from `running_apps`, which may have
  none, and adds `frontmost_app`, `menu_bar`, `focused_role` and a `dialog` or
  sheet. Titles can be missing without Screen Recording. `close` presses the
  window's own close button and leaves a save sheet open. Two windows of one
  application with the same bounds cannot be told apart, and are refused.
- **Pages.** `browser_state` reads one HTTP(S) page: headings, text and up to 64
  links, without the query and fragment of its URL. It does not list buttons and
  fields. Only a link that is exposed at one of five points can be activated.
  An open dialog answers `dialog_present` with no links; `look` shows its
  controls.
- **Input.** Coordinates are of the main display. Other displays are not seen.
  A pointer action also needs the same stack of windows over its target, and a
  key or line the same focused element, unchanged but for a caret. Return needs
  the whole window so. Chords use US key positions, with `primary` as Command.
  Log out, lock and Force Quit are refused; other global shortcuts, such as
  Command-Space, are not. There is no `drag`.
- **Launching.** `launch` and `navigate` take a bundle ID from `apps`, or a name
  that fits exactly one permitted application. The list limits these two
  commands only: a click can reach the Dock.
- **Waiting.** Between requests the helper listens for changes of focus, of
  accessible elements and, with image permission, of a reduced copy of the
  screen that it does not keep. An action reports `workspace_changes` and
  `pixels_changed`. `wait` without a text ends at any change, even one that has
  nothing to do with the last action.
- **Partial input.** `insert` reports `characters_sent` and `submitted`: what was
  posted, which does not say that the application took it. A press that gets no
  answer is `bound` with `confirmed: false`. Look before trying again.
- **Policy.** `allow` is refused.
