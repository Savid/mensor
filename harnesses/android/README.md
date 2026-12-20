# android-harness

The screen of an Android device, behind the [harness contract](../kit/HARNESS.md).
It runs on the device itself, as root (or the shell user), a static aarch64 binary that works the screen through the
tools in `/system/bin`: `dumpsys window`, a UiAutomation helper run by `app_process` (or `uiautomator dump`), `screencap`, `cmd input`, and `cmd activity`.
It is the mechanism: it reads what is in front, acts, and stops when something a caller would decide
on might have changed. Which apps it may read and work is the caller's policy, fixed when its daemon starts.

```sh
P='{"deny":["org.example.chat"]}'
android-harness --policy "$P" look                     # what is in front, and its elements as e1, e2, ...
android-harness --policy "$P" tap e3                   # tap element e3 of the last look, then look
android-harness --policy "$P" key back                 # back; then look
android-harness --policy "$P" launch com.android.settings
android-harness --policy "$P" screenshot               # a JPEG in the reply's media
android-harness --policy "$P" type --element e2 --submit 'wifi'
android-harness --policy "$P" wait --text 'Connected' --timeout_ms 10000
android-harness --policy "$P" swipe --from_x 370 --from_y 1200 --to_x 370 --to_y 400
android-harness stop
android-harness schema                                 # every command, the policy, their bounded inputs as JSON Schema
```

A caller runs it with its own session directory, the policy from its configuration, and `--json`:

```sh
/data/adb/android-harness schema
/data/adb/android-harness --dir /data/adb/android-harness.d --json \
    --policy '{"wake":true}' request '{"cmd":"look"}'
/data/adb/android-harness --dir /data/adb/android-harness.d --json stop
```

With `--json` every reply is the contract's envelope. `view` is what is in front and, when the request listed them,
the elements, one a line: `e3 view "Wi-Fi · Off" @371,295 click`. `facts` holds `foreground` (`package/.Activity`, a
`Known`), `window` (a focused window that is not an app's, such as `NotificationShade`), `locked`, `screen` (its size in
screen units), `changed` (whether this view differs from the one before), `elements` (the lines, a `Known`: `seen` when
this request listed them, `remembered` when an earlier one did and nothing has been acted on since, `unknown`
otherwise), `left_out`, and `look_failed` when an action's look could not be read. A screenshot's facts hold
`foreground`, `screen`, `image` and `region`. `trace` holds each act, each look, what came in front, and refusals.

| Command | Input | Stops with |
|---|---|---|
| `look` | `all` | done; refused (the policy); error |
| `screenshot` | `x`, `y`, `width`, `height` (a region, all four) | done with one JPEG (a PNG without the helper); refused; error |
| `tap` | `element` (operand), `text` (the element showing it), or `x` and `y` | done; changed (another app in front); guard (what it led to is refused); refused (no element, or several, shows `text`) |
| `swipe` | `from_x`, `from_y`, `to_x`, `to_y`, `ms` | as tap |
| `type` | `text` (operand: printable ASCII, no `%s`), `element`, `submit` | as tap; guard after k of n steps |
| `key` | `key` (operand): back, home, recents, enter, delete, tab, power, wake, volume_up, volume_down | as tap |
| `launch` | `package` (operand) | done when the requested package is in front, changed if another app takes focus, bound if the old app stays in front |
| `wait` | `text` or `gone`, `no_look`, `timeout_ms` (≤ 15000) | done (the text, or no target and the screen settled); changed (no target); guard; bound |
| `net` | `id` (operand), `url_has`, `since_ms`, `limit` (≤ 200); with `id`: `from`, `bytes` (≤ 1 MiB) | done with the requests kept, one a line, or one in full; refused when the policy denies Chrome, or no such request is kept |
| `steps` | `steps`: 1 to 12 of the commands above, each `{"cmd": …, its fields}` | done when every step is; else the first step's that was not, its detail `step k of n: …`; guard when a step after the first is refused; bound past 120 s |
| `stop` | | done |

Every action takes `no_look` (answer without listing the elements) and `settle_ms` (≤ 3000), a fixed wait after acting. Without `settle_ms` the action waits
for the screen to answer it (see below), at most 1.5 s, 3 s for `launch`. Coordinates are screen units: the pixels of a
screenshot of the whole screen, whose longer edge is at most 1568 (a 1440x3040 screen is 743x1568).

Exit codes: 0 done, 2 changed, guard or bound, 64 refused (nothing was done), 1 error.

## Reading the elements

The elements are read by a small helper, `helper/src/harness/Reader.java`, built into `helper/reader.jar` by
`helper/build.sh` and carried inside the binary. The daemon writes the jar into its session folder and starts it
once with `app_process`; the helper connects one UiAutomation (without suppressing the device's own accessibility
services) and keeps it, so a read takes tens of milliseconds.

The helper waits at most 1.5 s for a 200 ms spell without accessibility events, then reads what is there either
way. A read of a screen that had not gone quiet says `"settled": false` in its facts, with the elements it read.

The helper works the screen too, all in the one process:

- **Acts.** Taps, swipes, keys and text are injected as the input dispatcher's own events (`InputManager`'s
  `injectInputEvent`, as root), in a few milliseconds where `cmd input` starts a process for each. Typed keys are
  queued, and only the last is waited for. A launch still goes through `cmd activity`.
- **Waiting for the screen to answer.** After an act the helper waits for the screen to answer it: when no accessibility
  event comes within 450 ms the act changed nothing; when one does, until 100 ms pass without another (the read that
  follows waits out the rest of its 200 ms while the window and the guard are read). A launch waits for its app's window
  to be active too. With animations off, a tap that opens a page in Settings is answered in 170 to 360 ms. A caller's
  `settle_ms` is a fixed pause instead.
- **Waiting with no target.** Since every action already waits for its screen, a `wait` with neither `text` nor `gone`
  mostly meets a settled screen, where "until it changes" would only run out its timeout. So it views the screen, then
  has the helper wait from then for 1 s without accessibility events (a page still loading keeps sending them), then
  views it again: changed when it differs from the view before the wait, done with "nothing changed; the screen is
  settled" when not. A screen that is never quiet runs to the timeout, and says it kept moving. Without the helper it
  views every 250 ms, and an unchanged second is settled.
- **Reads.** `dumpsys window` and `dumpsys activity` come from the services' own dumps, in-process (about half the
  time).
- **Screenshots.** `UiAutomation.takeScreenshot`, scaled to screen units and sent as a JPEG of quality 80: about 0.2 s and
  90 KB for a full screen.

Each falls back to the shell's tools (`cmd input`, `dumpsys`, `screencap`) when the helper is not
there. Input falls back only before delivery begins. A missing or malformed acknowledgement
leaves delivery uncertain, so the harness stops without repeating the input.

Only one UiAutomation can connect at a time. On release the daemon closes the helper's input and
allows up to 350 ms for a clean disconnect before killing it. It waits for the helper to exit before
another owner can acquire the display. On a failed read the daemon closes the helper before
`uiautomator dump` reads instead. After three failures in a row the daemon uses `uiautomator dump` alone for 30 s, then
tries the helper again, so a UiAutomation held for a while by a test or a second harness costs the helper only
that long. The helper is the daemon's child, in its process group, and ends with it, at the end of
its stdin, or after thirty idle minutes (the next read starts it again): while it is connected the system says
accessibility is on, and Chrome builds its tree of a page only then, seconds after it is told. While it runs, a
`uiautomator dump` started by anything else is the one that loses:
Android 16 kills it. Stop the daemon first to use `uiautomator` by hand.

The helper asks for no interactive windows (`FLAG_RETRIEVE_INTERACTIVE_WINDOWS`): with it, the window manager keeps an
accessibility observer whose section in `dumpsys window -a` has lines at the margin, which the guard rightly takes for
a forged list of windows and refuses. Elements are clipped to their window's root instead. While the helper is
connected, the system's `accessibility_enabled` reads 1; it goes back when the helper ends. It suppresses no
accessibility service the device runs.

Rebuild the jar after changing the Java: `helper/build.sh` (JDK 17, and the Android SDK's build-tools 34.0.0 and
android-34 platform; `ANDROID_HOME` defaults to `~/Android/Sdk`), then commit `helper/reader.jar`. CI rebuilds it with
`helper/build.sh --check` and fails unless it is the committed jar byte for byte.

## Chrome's page

Chrome builds a page's accessibility tree only for an enabled accessibility service, which the helper is not, so its
elements are Chrome's toolbar and an empty view of the page. When Chrome is in front, a look also reads the page
through Chrome's DevTools socket (`@chrome_devtools_remote`, there while USB debugging is on; root or the shell user
may connect) and lists what its visual viewport shows after Chrome's own elements: links, buttons, fields and boxes to
check, and the text of each block, up to 300 characters a block, placed in screen units through the bounds of Chrome's
view. A tap by `text`, a `wait` for a text and `steps` work on them as on any element. Typing goes to the field a tap
focused.

How it reads (`src/page.rs`):

- Three messages are sent to read it: `Page.getFrameTree`, `Page.createIsolatedWorld` (a world named
  `android-harness`), and `Runtime.evaluate` of the harness's own script, `src/page.js`, in that world, where the
  page's scripts never see it. Nothing is enabled on the read's connection (no Runtime, Console, Network, Input), so
  no event tells the page it is read.
- Only the tab Chrome lists first is read, and only when the page says it is visible and the address bar, when it
  shows a host, shows that tab's.
- The connection to the tab last read stays open, so a read is a few round trips over the socket: tens of
  milliseconds on a long article. A read takes at most 600 ms; any failure, or no socket, leaves the look as it was.
- At most 150 items are taken from a page.

## Chrome's traffic

While Chrome is in front, a thread of the daemon records the network traffic of the tab in front, raw: each request
with its method, address and headers as sent (cookies and all), its post data, and the answer with its status, headers
as received (`set-cookie` and all) and its body. `net` lists what is kept, oldest first, one request a line
(`n17 GET 200 fetch 42 B 3 s ago <address>`), filtered by `url_has` and `since_ms`; `net 17` shows one in full, its
body from `from` for at most `bytes` characters (32 KiB by default; base64 for a binary body), and says in its facts
when more is left out.

It watches (`src/net.rs`) on one connection to the browser: `Target.setAutoAttach` for a session on each page with
each new one held at its start, `Network.enable` and `Network.disable` on the tab followed, `Network.getResponseBody`
and `Network.getRequestPostData` for what it reports, and `Runtime.runIfWaitingForDebugger` to let a held tab go.

- It records only while the daemon last saw Chrome in front, and for two minutes after; another app in front stops it
  at once. A launch of Chrome connects it first (up to 1.5 s;
  at once when Chrome is not running), so the tab the launch opens is recorded from its first request, the page's
  own answer and body included.
- A tab Chrome opens while the recorder is connected is held at its start until its network is watched, then let go
  at once, whether watching it worked or not. Chrome lets held tabs go itself
  when the connection closes: on a stop, an exit or a kill of the daemon (tested with `kill -9`).
- A stop keeps what was answered of the requests under way, saying their end was not seen, and closes the connection.
- What is kept lives in the session's folder, `net/`, in segments of JSON lines up to 8 MiB, the oldest dropped past
  200 MiB. A body is kept up to 4 MiB of characters; Chrome keeps bodies of up to 8 MiB for it to read. When the
  policy denies Chrome, `net` is refused.

## Element ids

The daemon keeps the last look's element table, so ids from one request are used in the next. An action takes the
ids away. Only the action's own look can supply new ids. Before tapping by id or text, including the
tap in a targeted `type`, the harness reads the controls again and checks for a unique match on the control, its
container, bounds, window and visible overlays. Inserting a row earlier in the tree can change the
control's index without changing its identity. If they changed and a fresh read succeeds, the result is `changed` with
`input_sent: false` and the new observation. In a batch this flag describes only the stopped step.
A change of activity or window focus during typing stops remaining input and reports `changed`.
For `--submit` or a `type` immediately followed by `key enter` in one batch, the harness checks the
native focused control across typing. A unique resource id lets that field move when the keyboard
opens. A field without an id can move vertically by at most half its height if it keeps the
same unique hint, package, class and size. Otherwise missing or reused ids require unchanged
bounds. Apps that never report a focused control get only the window checks. A truncated
native tree cannot confirm focus.
Raw coordinates and typing without an element have no control identity to compare.

A URL launch confirms which app is in front. Check the returned page separately for navigation success.
A `gone` wait searches full labels. It cannot confirm absence if rows were omitted, a scan was cut
short, the fallback hid editable text, Chrome is loading, its page bounds are missing or a page
read failed. Chrome's native screens can also lack page bounds. The page reader visits up to
6,000 text nodes and 24,000 elements. Visible embedded documents and open shadow trees make
the scan incomplete, except for unscaled iframes with at most one CSS pixel of content in
each dimension. Closed shadow roots can go undetected.
With `no_browser`, only the native UI is checked. A successful wait covers only the observed view.

Extracted controls omit values marked by Android password flags or input types (including visible
passwords), HTML password inputs and inputs with current-password or new-password autocomplete.
This can also hide a username or search value in a field marked as a visible password. The shell
fallback lacks input types, so it hides text and descriptions on native EditText and
AutoCompleteTextView fields and their descendants. Hints remain searchable unless marked
as passwords. A custom control without password metadata can still expose a value.
Screenshots, recorded network traffic and text supplied by the caller remain separate data sources.


## Steps

`steps` runs a list of the other commands in one request, for a sequence the caller can foresee, and saves a model step
per command. It is a list, not a script: no branches, no loops. Every step is checked against its command's spec before
the first runs, and each runs as its own request would, through the same wake, panel, policy and guard. The run stops at the first step that does not end done,
and the reply is that step's reason, the last step's view and facts with `steps: {ran, of}`, one trace line per step
run, and the image of any `screenshot` step. Ids exist only after a look, so a step taps by `text`: the element whose
label, text, description or hint is the whole text (case ignored), else the one that holds it; of several, the one
that can be tapped; none, or several still, is refused and the run stops there.

```sh
android-harness --policy "$P" steps --steps '[{"cmd":"launch","package":"com.android.settings"},
  {"cmd":"tap","text":"Battery"},{"cmd":"wait","text":"Battery usage","timeout_ms":5000}]'
```
## The policy

The startup policy: `--policy JSON` (or `@FILE`), from the caller's configuration, when the daemon starts. The daemon
keeps it; a call with another policy is refused (64, `the daemon runs with another policy; stop it first`), and a call
without `--policy` takes the daemon's. The harness has no list of its own.

- `deny`: packages never read or worked, nor any under them by prefix: `a.b` denies `a.b` and `a.b.c`, not `a.bc`.
  Refused while one owns the app in front, the focused window, or any visible window, or any element read; and while
  the list of windows cannot be trusted: none, one with no owner, or a title that forges lines. `launch` of a denied
  package is refused before anything is pressed. Back, home and wake always go through, so the caller can leave. An
  action re-checks before each step, and stops with `guard` when what it led to is denied; that view is not listed.
- `wake` (true or false; false when left out): before each command that reads or works the screen, a screen that is
  off or dozing is woken (`KEYCODE_WAKEUP`) and a lock screen that is not secure is taken away
  (`cmd window dismiss-keyguard`), within 2.5 s, read from the keyguard's part of `dumpsys window policy`. The reply
  then says `woke: true`, and its trace starts with what was pressed. A lock screen with a PIN, pattern or password
  (or a SIM PIN) is never got past: the command is refused (64) before anything is pressed. Whatever is in front once
  unlocked passes `deny` as always. `wake` is the policy's alone: no command takes it, so no request can
  turn it on.
- Set `no_browser` to true for UI-only sessions. This disables DevTools page access and
  network recording for the lifetime of the session.
- `screen_lock` takes an absolute file path in a trusted directory. Run all participants as the
  same OS user. The harness creates both lock files with owner-only permissions (0600).
  Each request takes an exclusive advisory flock before any display access, including wake
  and darkening. A busy display refuses the request immediately. The daemon closes the
  accessibility helper before releasing the display and discards observations on reacquisition.
  Reading recorded traffic with `net` is independent.
- `screen_idle_ms` keeps the display between requests for up to 300000 ms after completion.
  The default of 0 closes the helper and expires element ids after each request. Use `steps`
  for a sequence under one lock, or a positive idle time to reuse ids while ownership lasts.
  A guard or refusal releases ownership immediately.

  When the display is busy and the intent file (the path plus `.intent`) is free, the session
  reserves a retry with a shared lock on that file. The reservation lasts up to five seconds
  even at zero idle, or less with a shorter positive idle time. An owner yields at request
  completion, before renewal or at idle expiry. A reservation never interrupts a running
  request. A competing check can briefly hold the intent file and prevent a new reservation.
  Background users can yield by taking the intent file exclusively while acquiring
  the display. A fresh acquisition stamps the file modification time. Check the kernel lock
  for current ownership. Stop and process exit release ownership. Keep both files in place.
- `dark` (true or false; false when left out): before each command that reads or works the screen, and after its
  wake, the physical panel's power is turned off, the way scrcpy's `--turn-screen-off` does it (`SurfaceControl`'s
  `setDisplayPowerMode`, with the display tokens from the system server's `DisplayControl` on Android 14 and later),
  and once as the daemon starts (unless `light` is present or `screen_lock` is configured), so a boot does not leave it lit until the first
  command.
  The display stays on for everything else: apps draw, and reads, screenshots, screen recording and acts work as on a
  lit panel, while the phone shows black. About a millisecond when the panel is already off, about a quarter of a
  second when it was lit. A press of the power button (or a sleep and wake) lights it, for someone at the phone,
  until the next command. When the panel cannot be powered (no helper), the command goes on and its trace says
  `panel failed`.
- `light` (an absolute path; with `dark`): while that file exists the panel is lit instead, once, and left lit; remove
  it and the next command darkens the panel. An opt-out the owner can make without restarting anything. Both are the
  policy's alone: no request can set them.

## Sessions

`schema` reports `"sessions": "shared"`, whatever the policy: a phone has one screen, so two daemons on one
device tap, type and launch over each other. A caller runs one session per device at a time.

## Phone setup

What it needs:

- an arm64 phone: the binary is static aarch64;
- Android 11 or later, the helper's floor (API 30);
- root through `su`, from Magisk, KernelSU or APatch, granted to Shell: Magisk asks on the phone the first time; in
  KernelSU or APatch, turn Shell on in the manager's superuser list first, or `su` is not found. The harness also runs
  as the shell user from `adb shell`; root is for `setup.sh` and its `--boot` hook (in the root manager's
  `/data/adb/service.d`), and to keep its `--dir` out of the shell user's reach;
- USB debugging left on, for Chrome's page text and `net` (above);
- no PIN, pattern or password, if `wake` is to get past the lock screen.

Setting it up:

1. Root the phone, turn on USB debugging, and install adb on the computer.
2. Build it (see [Building](#building)), push it, and copy it as root to a place only root can write: root runs it. It
   is one file; the helper's jar is built in.

   ```sh
   adb push target/aarch64-unknown-linux-musl/harness/android-harness /data/local/tmp/
   adb shell "su -c 'cp /data/local/tmp/android-harness /data/adb/ && chmod 700 /data/adb/android-harness && rm /data/local/tmp/android-harness'"
   ```

3. Optional, `setup.sh` for speed: animations off, since the helper waits for accessibility events to go quiet after
   each act; Chrome and Settings compiled with `speed`; and Wi-Fi low-latency mode, for pages and the caller's link, at
   some battery cost while the screen is off. It prints the scales and compiles it changed, and a step that fails on
   stderr, then exits 1. A reboot drops the Wi-Fi mode, and an app update or OTA drops `speed`: `--boot` adds a
   `service.d` hook that reruns a root-only copy at every boot (logging beside it); between boots, rerun it by hand
   after a Chrome update. `--revert` resets rather than restores: animations to 1, either app compiled with `speed`
   back to how it was installed (`speed-profile` before Android 14), low latency off, and the hook removed.

   ```sh
   adb push harnesses/android/setup.sh /data/local/tmp/
   adb shell "su -c 'sh /data/local/tmp/setup.sh --boot'"
   ```

4. Call it as root, with the same `--dir` and `--policy` every time. The first call starts the daemon; a reboot ends
   it, and the next call starts it again. A policy in a root-only file saves quoting it over adb. To update the binary
   or change the policy, `stop` it first.

   ```sh
   adb shell "su -c '/data/adb/android-harness --dir /data/adb/android-harness.d --policy @/data/adb/android-harness.json look'"
   ```

   Keep `--dir` on `/data`, writable by root only and always used by the same user: it holds the socket, the helper's
   jar that root runs, and `net`'s cookies and bodies. Keep `light` where only you can create it.

## Building

From the repository's root:

```sh
make check-harnesses
```

`--release` is the workspace's release profile, built for size (opt-level `"s"`); a harness's binary is built with
`--profile harness` (opt-level 3), as `make build-harnesses` builds them all.

The tests drive the harness against a fake phone that moves between screens, from sanitized fixtures (every text a
placeholder), compare views against `tests/goldens` (`GOLDENS_WRITE=1` rewrites them), and check the built binary with
harness-kit's conformance checker. The page reader tests run local HTML fixtures in headless Chromium.
Set `CHROMIUM_BIN` to its executable and put `timeout` on the path.

For the device, a static aarch64 binary, linked by rustup's `rust-lld` with no C toolchain or Docker:

```sh
rustup target add aarch64-unknown-linux-musl
make build-android   # target/aarch64-unknown-linux-musl/harness/android-harness
```

Dependencies are std, serde and serde_json, and `rustix` (`process`): to end a timed-out tool's whole
process group without `unsafe`. The PNG's zlib stream is the harness's own
(`src/deflate.rs`: LZ77 and deflate's fixed Huffman codes), so no compression crate is needed; the tests decode it with
`miniz_oxide`, a dev-dependency only.
