# android-harness

The screen of an Android phone, behind the [harness contract](../kit/HARNESS.md). It runs on the phone itself, as root
(or the shell user): a static aarch64 binary that reads what is in front, taps, types and launches, and stops when
something a caller would decide on might have changed. Which apps it may read and work is the caller's policy, fixed
when its daemon starts.

```sh
P='{"deny":["org.example.chat"]}'
android-harness --policy "$P" look                     # what is in front, and its elements as e1, e2, ...
android-harness --policy "$P" tap e3                   # tap element e3 of the last look, then look
android-harness --policy "$P" tap --text 'Battery'     # tap what shows this text
android-harness --policy "$P" type --element e2 --submit 'wifi'
android-harness --policy "$P" launch --url https://example.org com.android.chrome
android-harness --policy "$P" wait --text 'Connected' --timeout_ms 10000
android-harness --policy "$P" screenshot               # a JPEG in the reply's media
android-harness stop
android-harness schema                                 # every command and the policy, as JSON Schema
```

[Setting up a phone](#phone-setup) comes first.

## Commands

| Command | Input | Stops with |
|---|---|---|
| `look` | `all` | done; refused (the policy); bound (it kept changing); error |
| `screenshot` | `x`, `y`, `width`, `height` (a region, all four) | done with one JPEG (a PNG without the helper); refused; error |
| `tap` | `element` (operand), `text`, or `x` and `y` | done; changed (another app in front, or the target is not what it was); guard (what it led to is denied); refused |
| `swipe` | `from_x`, `from_y`, `to_x`, `to_y`, `ms` | as tap. From a point to itself with `ms` 800, it holds |
| `type` | `text` (operand: printable ASCII), `element`, `submit` | as tap; guard after k of n steps |
| `key` | `key` (operand): back, home, recents, enter, delete, tab, power, wake, volume_up, volume_down | as tap |
| `launch` | `package` (operand), `fresh` (at its start screen), `url` (opened in it) | done when the package is in front; changed if another app is; bound if the old one stays; refused, with the apps there are, when it is not one |
| `wait` | `text` or `gone`, `no_look`, `timeout_ms` (≤ 15000) | done (met, or with neither, the screen is settled); changed (with neither, it differs from the last view); guard; bound |
| `net` | `id` (operand), `url_has`, `since_ms`, `limit` (≤ 200); with `id`: `from`, `bytes` (≤ 1 MiB) | done with Chrome's requests, one a line, or one in full; refused |
| `steps` | `steps`: 1 to 12 of the commands above, each `{"cmd": …, its fields}` | done when every step is; else as the first that was not, `step k of n: …`; bound past 120 s |
| `stop` | | done |

Every action then waits for the screen to answer it, at most 1.5 s (3 s for `launch`), and looks. `settle_ms`
(≤ 3000) is a fixed wait instead, and `no_look` answers without the elements. Coordinates are screen units: the pixels
of a screenshot of the whole screen, whose longer edge is at most 1568 (a 1440x3040 screen is 743x1568).

Exit codes: 0 done, 2 changed, guard or bound, 64 refused (nothing was done), 1 error.

`steps` is a list, not a script: no branches, no loops. Every step is checked before the first runs, each runs as its
own request would, and the run stops at the first that is not done. Tap by `text` in it: an element id works only in
the first step. The reply holds what each `look` and `net` showed, every `screenshot`, and the last step's view.

## What a look shows

`view` is what is in front, then the elements, one a line, with its state:

```
com.android.settings/.Settings, keyboard up, screen 743x1568
e1 edit "wifi" hint="Search settings" @371,138 click edit focused
e2 view "Wi-Fi · Off" @371,295 click hold
```

`facts` holds `foreground` (`package/.Activity`), `window` (a focused window that is not an app's, such as
`NotificationShade`), `locked`, `screen`, `changed` (whether this view differs from the one before), `elements` (how
many have an id: `seen` when this view lists them, `remembered` from an earlier one, `unknown` when no id can be used),
`left_out` and `incomplete` when not everything is listed, `settled` false when the screen was still changing, and
`look_failed`. `trace` holds each act and look, and what came in front.

- A look lists the active window only: not the keyboard, nor other windows beside or over it. A screenshot shows
  them all, but for windows their app marks secure, which are black.
- An action takes the ids away; its own look gives new ones. Before a tap on an element, or on a text the last look
  showed, the screen is read again: if the control is not the same one in the same place, nothing is sent, and the
  reply is `changed` with `input_sent: false` and the new view. A point has no control to check.
- Typing stops when a tap or the text brings another window in front, and in an app `submit` presses enter only while
  the same field has the focus. On a page the view after it says which field that is.
- A `gone` wait is done only when all of the view could be read. It could not when more than 300 elements or 16 KB
  were `left_out`, or for what `incomplete` says, such as a frame or a shadow tree in a page.
- The value of a field that a page or an app marks as a password is never listed. Without the helper no
  field's value is. Screenshots and `net` show what they show.

When Chrome is in front, its page is read through Chrome's DevTools socket and listed after Chrome's own controls:
links, fields with their labels, buttons, and the text of each block. That runs one script in an isolated world, where
the page cannot see it, and enables nothing.

## Chrome's traffic

While Chrome is in front, and for two minutes after it was last seen, the tab in front is recorded raw: each request
and answer with its headers, cookies, post data and body. `net` lists them (`n17 GET 200 fetch 42 B 3 s ago <address>`)
and `net 17` shows one, once it has ended. Nothing is changed, blocked or replayed.

A tab Chrome opens while the recorder is connected is held at its start until it is watched, and Chrome lets go of it
when the connection closes, however the daemon ends. A tab that `launch` opens may still lack its page's own request;
when `launch` starts Chrome itself, the first requests are missed. Frames of other sites and workers are not recorded.

It is kept in the session's folder, in `net/`: the newest 200 MiB, a body up to 4 MiB.

## The helper

The elements, input, screenshots and waits go through one process, `helper/src/harness/Reader.java`, which the binary
carries as `reader.jar` and starts with `app_process`. A read takes tens of milliseconds, where `uiautomator dump`
takes seconds. Without it everything but `dark` falls back to the tools in `/system/bin`: `uiautomator dump`,
`cmd input`, `screencap`. After three failures the helper is left alone for 30 s.

Android lets one program hold a UiAutomation connection, and the helper keeps it. While it runs, `uiautomator` started
by hand fails, and while another program has it, so does a look: stop the other one. The helper ends with the daemon, or
after 30 idle minutes. While it is connected, `accessibility_enabled` reads 1; it suppresses no accessibility service.

Input is never sent twice: when the helper does not say whether it arrived, the reply is an error that says so.

## The policy

`--policy JSON` (or `@FILE`), from the caller's configuration. The daemon keeps it: a call with another is refused, and
one without takes the daemon's. The harness has no list of its own, and no command can set any of these.

- `deny`: packages never read or worked, nor any under them: `a.b` denies `a.b` and `a.b.c`, not `a.bc`. Everything is
  refused while one owns the app in front, the focused window, any visible window or any element read, and while the
  list of windows cannot be trusted, as when a title forges lines of it. Back, home, wake and the launch of another
  app go through, so the caller can leave. An action checks again before each step. Denying Chrome refuses `net`.
- `wake`: before each command, wake a screen that is off and take away a lock screen that is not secure, within 2.5 s.
  A PIN, pattern, password or SIM PIN is never got past: the command is refused before anything is pressed. From
  Android 17 that is while the phone is locked: one that trusts where it is, as with Extend Unlock, is opened.
- `dark`: before each command, turn the physical panel off, as scrcpy's `--turn-screen-off` does. Apps still draw, and
  everything works, while the phone shows black. The power button lights it until the next command.
- `light`: an absolute path. While that file exists, `dark` leaves the panel lit.
- `no_browser`: never connect to Chrome's DevTools: no page text, no `net`.
- `screen_lock`: an absolute path, for several sessions that share the phone. See below.
- `screen_idle_ms`: how long to keep the screen between requests, at most 300000 (default 0).

### Sharing the screen

A phone has one screen, so `schema` reports `"sessions": "shared"`: two daemons tap over each other. Give each the same
`screen_lock`, in a folder only their one user can write.

A request takes the lock before it touches the screen, and is refused at once when another session has it. The lock is
let go after each request, and element ids with it: use `steps`, or a `screen_idle_ms` to keep both for a while. A
refusal or a guard lets go at once.

A refused session has the next turn: it holds `<path>.intent` shared for up to 5 s, and the owner gives way at the end
of its request. Another program can take part by locking `<path>.intent`, then `<path>`, exclusively with `flock`.
Leave both files in place. `net` needs no lock.

## Phone setup

What it needs:

- an arm64 phone with Android 12 or later;
- USB debugging, for adb;
- no PIN, pattern or password, if `wake` is to get past the lock screen;
- root, for Chrome's pages, `net` and `setup.sh`. The rest works [without it](#without-root).

### With root

Root is through `su`, from Magisk, KernelSU or APatch, granted to Shell: Magisk asks on the phone the first time; in
KernelSU or APatch, turn Shell on in the manager's superuser list.

1. Build it (see [Building](#building)), push it, and copy it as root to a place only root can write. It is one file.

   ```sh
   adb push target/aarch64-unknown-linux-musl/harness/android-harness /data/local/tmp/
   adb shell "su -c 'cp /data/local/tmp/android-harness /data/adb/ && chmod 700 /data/adb/android-harness && rm /data/local/tmp/android-harness'"
   ```

2. Optional, `setup.sh` for speed: animations off, since each action waits for the screen to go quiet (pages then see
   `prefers-reduced-motion`), and Wi-Fi low-latency mode, at some battery cost. It prints what it changed, and exits 1
   if a step failed. A reboot drops the Wi-Fi mode: `--boot` adds a `service.d` hook that runs a root-only copy after
   every boot. `--revert` resets rather than restores: animations to 1, low latency off, the hook gone.

   ```sh
   adb push harnesses/android/setup.sh /data/local/tmp/
   adb shell "su -c 'sh /data/local/tmp/setup.sh --boot'"
   ```

3. Call it as root, with the same `--dir` and `--policy` every time. The first call starts the daemon, as does the
   first after a reboot. `stop` it before updating the binary or changing the policy.

   ```sh
   adb shell "su -c '/data/adb/android-harness --dir /data/adb/android-harness.d --policy @/data/adb/android-harness.json look'"
   ```

   Keep `--dir` on `/data`, writable by root only: it holds the socket, the jar that root runs, and `net`'s cookies.
   Keep `light` and `screen_lock` where only you can create them.

### Without root

The harness runs as the shell user, as `adb shell` does:

```sh
adb push target/aarch64-unknown-linux-musl/harness/android-harness /data/local/tmp/
adb shell chmod 700 /data/local/tmp/android-harness
adb shell "cd /data/local/tmp && ./android-harness look"
```

- Android does not let the shell user connect to Chrome's DevTools socket. A look lists Chrome's own controls and nothing
  of its page, which only a screenshot shows, and `net` records nothing.
- Run every command as the shell user, `stop` included: root is another user, and is refused.
- Whatever else runs as the shell user, by adb or an app such as Shizuku, can drive the session and read its folder.

## Building

From the repository's root:

```sh
make check-harnesses                      # needs CHROMIUM_BIN and timeout, for the page tests
rustup target add aarch64-unknown-linux-musl
make build-android                        # target/aarch64-unknown-linux-musl/harness/android-harness
```

The tests drive the harness against a fake phone, from fixtures whose every text is a placeholder, and compare views
with `tests/goldens` (`GOLDENS_WRITE=1` rewrites them).

After changing the Java, run `helper/build.sh` (JDK 17, and the Android SDK's build-tools 34.0.0 and android-34
platform; `ANDROID_HOME` defaults to `~/Android/Sdk`) and commit `helper/reader.jar`. CI fails unless the two match.

The fallback's PNG is written by its own `src/deflate.rs`, which the tests decode with `miniz_oxide`.
