# desktop-harness on a Mac

`desktop-harness` runs on the Mac it works, macOS 14.2 or later, for the person
logged in at its screen. Its Swift helper, `desktop-harness.app`, uses AppKit,
Accessibility, ScreenCaptureKit and Core Graphics, and opens no network
listener.

## Set up

1. With the Command Line Tools and Rust, from the workspace root:

   ```sh
   cargo build --locked --profile harness -p desktop-harness
   harnesses/desktop/macos/build.sh target/harness
   ```

   `desktop-harness` starts the `desktop-harness.app` that lies beside it.
2. Ask for something. It answers `guard`, and macOS asks a person:

   ```sh
   target/harness/desktop-harness --policy '{"backend":"macos","launch":["com.apple.TextEdit"]}' state
   ```
3. Turn on `desktop-harness` in System Settings, Privacy & Security, under
   **Accessibility** and under **Screen & System Audio Recording**, and ask
   again. With `no_images` it needs Accessibility alone.

macOS asks once a session. Until both are on, every command but `status`, `apps`
and `release` is a `guard` that names what is missing; `status` says what there
is and never asks.

**After a rebuild** of the helper the access is gone, though System Settings
still shows it as on: without a signing identity macOS knows it by its exact
bytes. Remove its entry with − and add the new `desktop-harness.app` with +, or
set `CODESIGN_IDENTITY` for `build.sh`, the same each time. A rebuilt
`desktop-harness` alone changes nothing.

macOS 15 and later also ask at the first picture, and again about monthly,
whether it may bypass the private window picker: until someone answers,
everything is a `guard`. A managed Mac can set
[`forceBypassScreenCaptureAlert`](https://developer.apple.com/documentation/macos-release-notes/macos-15_1-release-notes).

## Who can use the access

The access is the helper's own: not the terminal's, nor that of the program that
runs `desktop-harness`. The helper has the hardened runtime and starts with no
environment, so no library is loaded into it, and a program put in its place has
no access.

What stays open: any program that runs as you can start `desktop-harness`, or
the helper, and work your screen through it. A policy does not stop that, as
whoever starts it gives the policy.

`launch` limits what the commands `launch` and `navigate` open. It is **not an
application sandbox**: clicks reach the Dock, menus and other windows, and keys
can start a terminal and run commands.

## What differs from Linux

- **System prompts.** A macOS consent or authentication window, on any layer,
  stops every action with `guard` and `human_action_required`, and drops earlier
  frames and IDs. Only a person should answer it. It is recognised by the owner
  of its window. Input is also refused where it would go to a window of a part
  of macOS that is not known to ask nothing, so a new kind of prompt is not
  answered. A prompt an application draws itself is not recognised.
- **System Settings** can be opened and read, but takes no input, on any page:
  it could switch permissions on.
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
- **Displays.** Only the main one is seen, and coordinates are of it. Keys are
  refused while the focused window is wholly on another.
- **Not a person's input.** A program can tell that a person took over: what the
  helper posts leaves `CGEventSource`'s clocks of the hardware
  (`hidSystemState`) alone for each kind of input, such as `keyDown`,
  `leftMouseDown`, `mouseMoved` and `scrollWheel`. The clock of any kind
  (`kCGAnyInputEventType`) starts again at what programs post too: do not ask it.
- **Input.** A pointer action also needs the same stack of windows over its
  target, and a key or line the same focused element, unchanged but for a caret.
  Return needs the whole window so. Chords use US key positions, with `primary` as Command.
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
