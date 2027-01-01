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

   `make build-harnesses` does both, for every harness that builds on a Mac. `desktop-harness` starts
   the `desktop-harness.app` that lies beside it.
2. Ask for something. It answers `guard`, and macOS asks a person:

   ```sh
   target/harness/desktop-harness --policy '{"backend":"macos","launch":["com.apple.TextEdit"]}' state
   ```
3. Turn on `desktop-harness` in System Settings, Privacy & Security, under
   **Accessibility** and under **Screen & System Audio Recording**, and ask
   again. With `no_images` it needs Accessibility alone.

   **From macOS 27.3 on** Accessibility is for assistive programs, and others are
   under [System & App Protection Override](https://developer.apple.com/documentation/macos-release-notes/macos-27_3-release-notes),
   where Apple guides a person to allow single applications. Sending keys and
   clicks may need more than that: as long as macOS withholds it, everything is a
   `guard`, unless the policy is `read_only`. What was allowed before stays. This
   has not been tried on 27.3.

macOS shows one question at a time: for the screen once Accessibility is on, and
each once a session. Until both are on, every command but `status`, `apps`
and `release` is a `guard` that names what is missing; `status` says what there
is and never asks.

**After a rebuild** of the helper the access is gone, though System Settings
still shows it as on: without a signing identity macOS knows it by its exact
bytes. Remove its entry with − and add the new `desktop-harness.app` with +, or
set `CODESIGN_IDENTITY` for `build.sh`, the same each time. Then whatever is
signed with that identity and the same identifier has the access, older helpers
too. A rebuilt `desktop-harness` alone changes nothing.

macOS 15 and later also ask at the first picture, and again about monthly,
whether it may bypass the private window picker: until someone answers,
everything is a `guard`, unless the policy has `system_windows`. A managed Mac
can set [`forceBypassScreenCaptureAlert`](https://developer.apple.com/documentation/macos-release-notes/macos-15_1-release-notes).

## Who can use the access

The access is the helper's own: not the terminal's, nor that of the program that
runs `desktop-harness`. The helper has the hardened runtime and starts with no
environment, so no library is loaded into it, and a program put in its place has
no access.

What stays open: any program that runs as you can start `desktop-harness`, or
the helper, and see your screen and work it through that. A policy does not stop
it, as whoever starts it gives the policy, and ending one caller does not stop
another.

`launch` limits what the commands `launch` and `navigate` open. It is **not an
application sandbox**: clicks reach the Dock, menus and other windows, and keys
can start a terminal and run commands.

## What differs from Linux

- **System prompts.** A macOS consent or authentication window, on any layer,
  stops every action with `guard` and `human_action_required`, and drops earlier
  frames and IDs. Only a person should answer it, unless the policy has
  `system_windows`, below. It is recognised by the owner of its window. Input is
  also refused where it would go to a window of a part of macOS that is not known
  to ask nothing, so a new kind of prompt is not answered. That goes for notifications and for widgets of Notification Center
  too. A prompt an application draws itself is not recognised.
- **System Settings** can be opened and read, but takes no input, on any page:
  it could switch permissions on. A click counts for the window that macOS would
  give it to: an overlay that lets clicks through hides nothing, and another
  window over System Settings works as usual.
- **With `system_windows`** in the policy neither of these two points holds, but
  for the login and lock window, which also asks about logging out and
  restarting. **Whoever steers the harness can then give any program on this Mac,
  itself too, access to files, the camera or the screen, and so can a page or a
  file that talks it into that.** Clicks and keys go to:
  - permission windows, and the question whether to open a downloaded program
  - System Settings, on every page
  - password windows: nothing is typed into a password field, but their buttons
    work, such as *Cancel*
  - notifications, and every other part of macOS, known here or not.

  The program that asks is in `system_panel`, if it is one of those known here,
  and `human_action_required` says that a password or a finger may be wanted. In
  System Settings it says so only while a sheet has a password field, so not when
  a finger alone is asked for. System Settings is not in `system_panel`, and
  neither are notifications: they are not in `state` or `look` either, and only a
  click in a screenshot reaches them.
- **Windows.** `state` lists windows apart from `running_apps`, which may have
  none, and adds `frontmost_app`, `menu_bar`, `focused_role` and a `dialog` or
  sheet. In front is the window that has the keyboard, by what accessibility says:
  a list of suggestions that its application opens above it is not, so a line goes
  on under one, and only a click where the list is counts as changed. If
  accessibility says late that another window has it, a key can still go to the
  one that had it a moment before. Titles can be missing without Screen Recording.
  `close` presses the window's own close button and leaves a save sheet open. Two
  windows of one application with the same bounds cannot be told apart, and are
  refused.
- **Pages.** `browser_state` reads one HTTP(S) page, or with `file_urls` a file of
  this Mac: headings, text and up to 64 links, without the query and fragment of
  its URL. It does not list buttons and fields. Only a link that is exposed at one
  of five points can be activated. An open dialog answers `dialog_present` with no
  links; `look` shows its controls.
- **Displays.** Only the main one is seen, and coordinates are of it. Keys are
  refused while the focused window is wholly on another.
- **Not a person's input.** A program can tell that a person took over: what the
  helper posts leaves `CGEventSource`'s clocks of the hardware
  (`hidSystemState`) alone for each kind of input, such as `keyDown`,
  `leftMouseDown`, `mouseMoved` and `scrollWheel`. The clock of any kind
  (`kCGAnyInputEventType`) starts again at what programs post too: do not ask it.
  Trackpad gestures other than scrolling, and media keys, have no clock.
- **Input.** A pointer action also needs the same stack of windows over its
  target, and a key or line the same focused element, unchanged but for a caret,
  which may be at most 5 points wide beside a click. Return needs the whole window
  so, and so does any key where macOS says that nothing has the focus, as in a
  game that draws itself. There the same windows must be on the screen too, as
  another application's panel can take the keyboard without being in front, and
  secure input must be off. What was posted just before such a panel opened can
  still reach it. An application that gives no answer at all gets no keys. Which
  application has the keyboard is then read from what macOS fills in beside the
  error "no value". Apple does not document that, and it was seen on macOS 15
  only: on a version that fills in nothing, keys there stay refused. With
  `moving_screen` in the policy a change of pixels is only told, but the windows
  are compared as before. Chords use US key positions, with `primary` as Command.
  Log out, lock and Force Quit are refused; other global shortcuts, such as
  Command-Space, are not. There is no `drag`.
- **Launching.** `launch` and `navigate` take a bundle ID from `apps`, or a name
  that fits exactly one permitted application. The list limits these two
  commands only: a click can reach the Dock.
  macOS leaves an application behind if a key is pressed elsewhere while it
  starts, so it is then activated, for up to 3 seconds until it is ready for
  that. If another one is still in front, the answer is `bound` and names it,
  with what `activate` returned if it was called: use `focus` then, as a second
  `navigate` can open another tab. Nothing is activated over a question of
  macOS's.
  Both can take the front from a person typing elsewhere, unless the caller pauses.
- **Waiting.** Between requests the helper listens for changes of focus, of
  accessible elements and, with image permission, of a reduced copy of the
  screen that it does not keep. An action reports `workspace_changes` and
  `pixels_changed`. `wait` without a text ends at any change, even one that has
  nothing to do with the last action.
- **Partial input.** `insert` reports `characters_sent` and `submitted`: what was
  posted, which does not say that the application took it. A press that gets no
  answer is `bound` with `confirmed: false`. Look before trying again.
- **Policy.** `allow` is refused.
