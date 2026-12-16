# android-harness

The screen of an Android device, behind the [harness contract](../kit/HARNESS.md).
It runs on the device itself, as root (or the shell user), a static aarch64 binary that works the screen through the
tools in `/system/bin`: `dumpsys window`, a UiAutomation helper run by `app_process` (or `uiautomator dump`), `screencap`, `cmd input`, `cmd activity` and
`cmd settings`. It is the mechanism: it reads what is in front, acts, and stops when something a caller would decide
on might have changed. Which apps it may read and work is the caller's policy, fixed when its daemon starts.

```sh
P='{"allow":["com.android.settings"],"deny":["org.example.chat"]}'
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
    --policy '{"allow":["com.android.settings","com.android.chrome"]}' request '{"cmd":"look"}'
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
| `launch` | `package` (operand) | done when it is in front; changed when another app is |
| `wait` | `text` or `gone`, `no_look`, `timeout_ms` (≤ 15000) | done (the text, or no target and the screen settled); changed (no target); guard; bound |
| `net` | `id` (operand), `url_has`, `since_ms`, `limit` (≤ 200); with `id`: `from`, `bytes` (≤ 1 MiB) | done with the requests kept, one a line, or one in full; refused when the policy leaves `net` off or keeps Chrome out, or no such request is kept |
| `steps` | `steps`: 1 to 12 of the commands above, each `{"cmd": …, its fields}` | done when every step is; else the first step's that was not, its detail `step k of n: …`; guard when a step after the first is refused; bound past 120 s |
| `stop` | | done |

Every command but `stop` takes `deny` and `allow`, which only narrow the policy's; every action takes `no_look` (answer
without listing the elements) and `settle_ms` (≤ 3000), a fixed wait after acting. Without `settle_ms` the action waits
for the screen to answer it (see below), at most 1.5 s, 3 s for `launch`. Coordinates are screen units: the pixels of a
screenshot of the whole screen, whose longer edge is at most 1568 (a 1440x3040 screen is 743x1568).

Exit codes: 0 done, 2 changed, guard or bound, 64 refused (nothing was done), 1 error.

## Reading the elements

The elements are read by a small helper, `helper/src/harness/Reader.java`, built into `helper/reader.jar` by
`helper/build.sh` and carried inside the binary. The daemon writes the jar into its session folder and starts it
once with `app_process`; the helper connects one UiAutomation (without suppressing the device's own accessibility
services) and keeps it, so a read takes tens of milliseconds where `uiautomator dump` takes about 2.5 s: that one
starts a Java runtime and connects every time, then waits up to 10 s for the screen to stop.

The helper waits at most 1.5 s for a 200 ms spell without accessibility events, then reads what is there either
way. A read of a screen that had not gone quiet says `"settled": false` in its facts, with the elements it read.

The helper works the screen too, all in the one process:

- **Acts.** Taps, swipes, keys and text are injected as the input dispatcher's own events (`InputManager`'s
  `injectInputEvent`, as root), in a few milliseconds where `cmd input` starts a process for each. Typed keys are
  queued, and only the last is waited for. A launch still goes through `cmd activity`.
- **Waiting for the screen to answer.** After an act the helper waits for the screen to answer it: when no accessibility
  event comes within 450 ms the act changed nothing; when one does, until 100 ms pass without another (the read that
  follows waits out the rest of its 200 ms while the window and the guard are read). A launch waits for its app's window
  to be active too. This replaces a fixed pause: with animations off, a tap that opens a page in Settings is answered
  in 170 to 360 ms. A caller's `settle_ms` is still a fixed pause.
- **Waiting with no target.** Since every action already waits for its screen, a `wait` with neither `text` nor `gone`
  mostly meets a settled screen, where "until it changes" would only run out its timeout. So it views the screen, then
  has the helper wait from then for 1 s without accessibility events (a page still loading keeps sending them), then
  views it again: changed when it differs from the view before the wait, done with "nothing changed; the screen is
  settled" when not. A screen that is never quiet runs to the timeout, and says it kept moving. Without the helper it
  views every 250 ms, and an unchanged second is settled.
- **Reads.** `dumpsys window` and `dumpsys activity` come from the services' own dumps, in-process (about half the time),
  and the guard's quiet settings from the settings provider (2 ms where `cmd settings` takes 50).
- **Screenshots.** `UiAutomation.takeScreenshot`, scaled to screen units and sent as a JPEG of quality 80: about 0.2 s and
  90 KB for a full screen, where `screencap` and the harness's own PNG took 0.6 s and several times the bytes.

Each falls back to the shell's tools (`cmd input`, `dumpsys`, `cmd settings`, `screencap`) when the helper is not
there; an injection the helper refuses is not tried again another way.

One UiAutomation can be connected at a time. If the helper fails, it is killed and waited for before
`uiautomator dump` reads instead; after three failures in a row the daemon uses `uiautomator dump` alone for 30 s, then
tries the helper again (another UiAutomation held for a while, by a test or a second harness, no longer costs the
helper for the daemon's life). The helper is the daemon's child, in its process group, and ends with it, at the end of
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
through Chrome's DevTools socket (`@chrome_devtools_remote`, there while USB debugging is on; root may connect) and
lists what its visual viewport shows after Chrome's own elements: links, buttons, fields and boxes to check, and the
text of each block, up to 300 characters a block, placed in screen units through the bounds of Chrome's view. A tap by
`text`, a `wait` for a text and `steps` work on them as on any element. Typing goes to the field a tap focused. Any app can
bind that abstract name first, so the harness talks to the socket only when its peer's uid (`SO_PEERCRED`) is the owner
of `/data/data/com.android.chrome`, and refuses it otherwise.

It only reads (`src/page.rs`):

- Three messages are ever sent to read it, and one check in front of the socket refuses any other but `net`'s, which
  only watch (below): `Page.getFrameTree`, `Page.createIsolatedWorld` (a world named `android-harness`), and
  `Runtime.evaluate` of the harness's own script, `src/page.js`, in that world, where the page's scripts never see it.
  Nothing is enabled on the read's connection (no Runtime, Console, Network, Input), so no event tells the page it is
  read, and the caller never supplies a script or a message.
- Only the tab Chrome lists first is read, and only when the page says it is visible and the address bar, when it
  shows a host, shows that tab's. An incognito window is secure, and is never read.
- The connection to the tab last read stays open, so a read is a few round trips over the socket: tens of
  milliseconds on a long article. A read takes at most 600 ms; any failure, or no socket, leaves the look as it was.
- Password fields give no value. At most 150 items are taken from a page.

## Chrome's traffic

Only when the policy sets `net`: while Chrome is in front, a thread of the daemon records the network traffic of the
tab in front: each request with its method, address and headers as sent, its post data, and the answer with its
status, headers as received and its body. Post data and bodies can hold what was typed into a page, and the caller's
history keeps what `net` shows, so leave `net` off unless the work needs it. `Cookie`, `Set-Cookie`, `Authorization`
and `Proxy-Authorization` are kept only when the policy also sets `net_secrets`; otherwise each says it was hidden. `net` lists what is kept, oldest first, one request a line
(`n17 GET 200 fetch 42 B 3 s ago <address>`), filtered by `url_has` and `since_ms`; `net 17` shows one in full, its
body from `from` for at most `bytes` characters (32 KiB by default; base64 for a binary body), and says in its facts
when more is left out.

It only watches (`src/net.rs`), through the same check in front of the socket, on one connection to the browser:
`Target.getBrowserContexts` for Chrome's default profile, `Target.setAutoAttach` for a session on each page with each
new one held at its start, `Network.enable` and `Network.disable` on the tab followed, `Network.getResponseBody` and
`Network.getRequestPostData` for what it reports, and `Runtime.runIfWaitingForDebugger` to let a held tab go. Nothing
that changes, blocks, replays or clears a request, a cookie or the cache can be sent, and no script of the page's is
run (`Runtime.enable` is never sent).

- It records only while the daemon last saw Chrome in front, readable and not secure, and for two minutes after;
  another app or an incognito window in front stops it at once. A launch of Chrome connects it first (up to 1.5 s;
  at once when Chrome is not running), so the tab the launch opens is recorded from its first request, the page's
  own answer and body included.
- A tab Chrome opens while the recorder is connected is held at its start until its network is watched, then let go
  at once, whether watching it worked or not; an incognito one is let go unwatched. Chrome lets held tabs go itself
  when the connection closes: on a stop, an exit or a kill of the daemon (tested with `kill -9`).
- A stop keeps what was answered of the requests under way, saying their end was not seen, and closes the connection.
- Only a tab of Chrome's default profile is recorded: an incognito tab's profile is another, and is never watched.
- What is kept lives in the session's folder, `net/`, in segments of JSON lines up to 8 MiB, the oldest dropped past
  200 MiB. A body is kept up to 4 MiB of characters; Chrome keeps bodies of up to 8 MiB for it to read. When the
  policy leaves `net` off or keeps Chrome out, nothing is recorded and `net` is refused.

## Element ids

The daemon keeps the last look's element table, so ids from one request are used in the next. An action takes the
ids away: after it, its own look's ids hold, or none when it did not look. A tap on an element is refused when the
window in focus or the activity in front is not the one the look saw.


## Steps

`steps` runs a list of the other commands in one request, for a sequence the caller can foresee, and saves a model step
per command. It is a list, not a script: no branches, no loops. Every step is checked against its command's spec before
the first runs, and each runs as its own request would, through the same wake, panel, policy and guard, with the
request's `deny` and `allow` (a step carries none of its own). The run stops at the first step that does not end done,
and the reply is that step's reason, the last step's view and facts with `steps: {ran, of}`, one trace line per step
run, and the image of any `screenshot` step. Ids exist only after a look, so a step taps by `text`: the element whose
label, text, description or hint is the whole text (case ignored), else the one that holds it; of several, the one
that can be tapped; none, or several still, is refused and the run stops there.

```sh
android-harness --policy "$P" steps --steps '[{"cmd":"launch","package":"com.android.settings"},
  {"cmd":"tap","text":"Battery"},{"cmd":"wait","text":"Battery usage","timeout_ms":5000}]'
```
## The policy

The startup policy holds a `deny` and an `allow` list: `--policy JSON` (or `@FILE`), from the caller's configuration,
when the daemon starts. The daemon keeps it; a call with another policy is refused (64, `the daemon runs with another
policy; stop it first`), and a call without `--policy` takes the daemon's. A request's own lists only narrow it:

- a request's `allow` must be within the policy's (each package in it; one outside is refused, nothing done), and
  then is the allow list; with no `allow`, the policy's applies;
- a request's `deny` is added to the policy's.

The lists that apply are enforced on every read and every act; the harness has no list of its own.

- `deny`: packages never read or worked, nor any under them by prefix: `a.b` denies `a.b` and `a.b.c`, not `a.bc`.
  Refused while one owns the app in front, the focused window, or any visible window, or any element read.
- `allow`: when given, the only packages read or worked; given and empty, none. The app in front, the focused window and every visible window
  must be allowed, but for those around any app: the system's (`android`, and `com.android.systemui` but its
  notification shade), the keyboard, and the home app's taskbar. `launch` opens only allowed packages.
- With either list, the screen is not read while what is in front can show other apps' content:
  - the notification shade or the lock screen has focus;
  - the recent apps (`RecentsActivity`), or the home app's overview, shortcut menus or notification dots, by element
    id; `key recents` is refused;
  - Settings' notification history and conversation pages, by activity or by the fragment in the focused task;
  - pop-up notifications (`heads_up_notifications_enabled`) or Do Not Disturb (`zen_mode`) turned back from how they
    were when the session first checked;
  - a list of windows that cannot be trusted: none, one with no owner, or a title that forges lines.
- A screenshot is refused while the home screen is in front, unless the home app is allowed, and when what is in
  front changed while it was taken.
- While the shade or lock screen has focus only back, home, wake and a swipe up go through. Back, home and wake always
  go through, so the caller can leave.
- An action re-checks before each step, and stops with `guard` when what it led to is refused; that view is not
  listed.
- `wake` (true or false; false when left out): before each command that reads or works the screen, a screen that is
  off or dozing is woken (`KEYCODE_WAKEUP`) and a lock screen that is not secure is taken away
  (`cmd window dismiss-keyguard`), within 2.5 s, read from the keyguard's part of `dumpsys window policy`. The reply
  then says `woke: true`, and its trace starts with what was pressed. A lock screen with a PIN, pattern or password
  (or a SIM PIN) is never got past: the command is refused (64) before anything is pressed. Whatever is in front once
  unlocked passes the checks above as always. `wake` is the policy's alone: no command takes it, so no request can
  turn it on.
- `net` (true or false; false when left out): record Chrome's traffic for the `net` command (see Chrome's traffic).
  `net_secrets` (needs `net`) keeps the headers that carry credentials. Like `wake`, both are the policy's alone.
- `dark` (true or false; false when left out): before each command that reads or works the screen, and after its
  wake, the physical panel's power is turned off, the way scrcpy's `--turn-screen-off` does it (`SurfaceControl`'s
  `setDisplayPowerMode`, with the display tokens from the system server's `DisplayControl` on Android 14 and later),
  and once as the daemon starts (unless the `light` file is there), so a boot does not leave it lit until the first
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

## Building

From the repository's root:

```sh
make check-harnesses
```

`--release` is the workspace's release profile, built for size (opt-level `"s"`); a harness's binary is built with
`--profile harness` (opt-level 3), as `make build-harnesses` builds them all.

The tests drive the harness against a fake phone that moves between screens, from sanitized fixtures (every text a
placeholder), compare views against `tests/goldens` (`GOLDENS_WRITE=1` rewrites them), and check the built binary with
harness-kit's conformance checker.

For the device, a static aarch64 binary, linked by rustup's `rust-lld` with no C toolchain or Docker:

```sh
rustup target add aarch64-unknown-linux-musl
make build-android   # target/aarch64-unknown-linux-musl/harness/android-harness
```

Dependencies are std, serde and serde_json, and `rustix` (`process` and `net`): to end a timed-out tool's whole
process group and to read the uid behind Chrome's socket, without `unsafe`. The PNG's zlib stream is the harness's own
(`src/deflate.rs`: LZ77 and deflate's fixed Huffman codes), so no compression crate is needed; the tests decode it with
`miniz_oxide`, a dev-dependency only.
