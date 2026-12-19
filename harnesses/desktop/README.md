# desktop-harness

A shared desktop behind the [harness contract](../kit/HARNESS.md).
The Rust daemon owns the session, schema, timeouts and advisory screen lock.
It runs one private Python 3 helper with embedded adapters for the Linux
desktop libraries. The experimental [macOS backend](macos/README.md) uses
a Swift helper in the target graphical session. Without a backend the
binary opens no desktop.

## Run an isolated desktop

From the workspace root on Linux with Docker, Cargo, jq and GNU tar, run
`make test-desktop` to build and test both desktops. Image builds download
Debian packages. Each test gets an offline, unprivileged container with a
read-only root, writable temporary memory, a private session bus and software
rendering. No host directories, devices or display sockets are passed in.

For a persistent session, choose `wayland` for headless Mutter or `x11` for
Xvfb and Openbox. Both open GNOME Text Editor with a blank document.
Each invocation of `run.sh` starts a different desktop.

```sh
lab="$PWD/harnesses/desktop/docker"
DESKTOP_CONTAINER=$("$lab/run.sh" wayland)
export DESKTOP_CONTAINER
"$lab/desktop.sh" --json status
"$lab/desktop.sh" look
"$lab/desktop.sh" --json request '{"cmd":"screenshot","size":960}' | jq '.facts'
"$lab/desktop.sh" release
```

Use the wrapper as an ordinary harness on the machine running Docker. The
hand needs the container ID, and the wrapper needs permission to run
`docker exec`. For example, with a local host listening and its hand token
already set, run the following in the same shell.

```sh
mensor hand --mind lab --hand desktop-lab --capabilities '' \
  --harness "desktop=$lab/desktop.sh" \
  --harness-env desktop=DESKTOP_CONTAINER \
  --harness-policy 'desktop={"launch":["org.gtk.Demo4.desktop"]}'
```

The wrapper maps the leading `--dir` to an opaque session name under
`/tmp` inside the container. It accepts inline JSON policy, supplies the
container's backend and never falls back to the host desktop. All hands
pointing at the same container share one display. Give each concurrent
hand a different container for independent work.

`release` closes the connection and gives up the lock. `stop` also ends that
harness daemon. The container lives until stopped explicitly. To discard
the entire temporary desktop and its files, run
`docker stop -t 2 "$DESKTOP_CONTAINER"`. Docker keeps its image cache.

## Arch Linux containers

From the workspace root, build the common Arch image once. Each start
creates a named container with an independent 1440×900 virtual display.
No host directories or display sockets are mounted. Desktops run as uid
1000 with all capabilities dropped, a read-only root and temporary home.
Stopping a desktop discards the files in its home directory.

```sh
lab="$PWD/harnesses/desktop/docker"
"$lab/arch/run.sh" build
export DESKTOP_CONTAINER=$("$lab/arch/run.sh" xfce)
"$lab/desktop.sh" --json state
"$lab/desktop.sh" stop
```

| Profile | Desktop | Display | Network |
| --- | --- | --- | --- |
| xfce | Xfce with Xfwm | X11 via Xvfb | None |
| mate | MATE with Marco | X11 via Xvfb | None |
| gnome | GNOME Shell with Mutter | Wayland headless | None |
| sway | Sway | Wayland headless | None |
| xfce-web | Xfce with Xfwm | X11 via Xvfb | Filtered public web |

Containers are named `desktop-arch-<profile>`. For an existing container
use its full ID from `docker inspect --format '{{.Id}}' desktop-arch-xfce`.
The shell and desktop components run on private buses without a display
manager or full system services. GNOME uses the private Mutter test backend.
Its shell and app may both claim focus. With automatic observations, `look`
returns the screen in that case. Sway retains a virtual keyboard on its
headless seat to keep the focused app accessible.

The optional web profile shares only the network namespace of a dedicated
`arch-net-xfce` container. That container installs the firewall before
dropping privileges. It rejects private IPv4 ranges including the tailnet,
disables IPv6 and allows public HTTP(S), QUIC and two DNS resolvers.
Keep the gateway running for the lifetime of the desktop.

## Operations

| Command | Result or effect |
| --- | --- |
| `status` | Backend and advertised accessibility, image and input support. A portal still needs consent. |
| `windows`, `focus --window ID` | List visible windows and request focus for an observed window. Wayland focus depends on the application's AT-SPI implementation. |
| `state` | Focus, window IDs and native close support. With target checks, also probe for an accessible dialog. |
| `close` | Request graceful closure of 1–16 distinct observed window IDs. See the JSON example below. |
| `look` | Active window and up to 128 accessible controls with IDs and state. |
| `activate --element ID` | Invoke an observed control's activation action. |
| `type --element ID --text TEXT` | Replace an editable element's contents, including Unicode. An empty string clears the field. |
| `wait [--text TEXT] [--timeout MS]` | Wait for literal text, or omit it to watch for change. Bounded to 15 seconds. |
| `screenshot [--size PX]` | Return one image and a frame ID. The longest edge defaults to 1600 pixels. |
| `move`, `click`, `drag`, `scroll` | Use `--frame ID --x X --y Y` in **returned image** pixels. Click accepts `--button left\|middle\|right` and `--double`. Drag adds `--to_x` and `--to_y`. Scroll adds `--direction` and optional `--ticks`. |
| `key --frame ID --key primary+s` | Send one key chord using XKB names such as `Return` or `Shift_L`. Use explicit modifiers for shifted symbols. |
| `insert --frame ID --text TEXT` | Enter text in one request. Add `--submit` to press Return after a single line. |
| `page --frame ID --direction down` | Send Page Down or Page Up once to the focused view. Use `scroll` for smaller adjustments. |
| `media --window ID --action play` | Request play or pause on a single visible accessible player in the focused browser. |
| `navigate --app ID.desktop URL` | Open HTTP(S) in a permitted visible handler. Use `--app default` for the desktop default. A bare domain uses HTTPS. |
| `launch --app ID.desktop` | Request launch of an allowed installed desktop entry. |
| `release` | Immediately discard observations and give up the screen. |

Use `schema` for precise JSON fields and bounds. An action reports submission.
Observe again to verify the result. By default raw input rechecks the entire captured
frame and foreground before acting. A blinking caret, clock or animation
can invalidate a frame. Prefer accessible actions on changing screens.
The check and input cannot be atomic with physical user activity.

### Closing windows

Use `state` first and select only rows with `closeable: true`. For example,
if two X11 application windows have the IDs below, send one request.

```sh
desktop-harness --json request '{"cmd":"close","windows":["x01200003","x01600005"]}'
```

The harness validates the entire list before acting, then checks each
window again before requesting closure in order. A change of focus or
layout alone is fine. A changed app, title, process or unsupported target
stops the batch. The harness checks for removal from the native window
list, allowing up to 750 ms per request within a five second batch budget.
Backend calls can add latency. The result lists verified `closed` IDs,
an unconfirmed `pending` ID if any and untouched `skipped` IDs. A pending
window may still close later. Inspect before retrying. With automatic
observations an incomplete batch can include a screenshot and dialog
controls. The harness never selects a confirmation or forces a process
to exit. An application can close immediately without asking.

X11 requires a managed normal window with WM_DELETE_WINDOW and an EWMH
window manager supporting _NET_CLOSE_WINDOW. Docks, desktop surfaces,
dialogs and clients that disallow close are excluded. Hyprland and Sway
limit close to supported native nonfloating clients. Read-only sessions,
app allowlists, portal Wayland and private Mutter cannot use native close.

## Native session environment

The hand clears the harness environment. Start the hand inside the intended
graphical session. Pass the variables from that session explicitly. For
example, these are the harness arguments for an X11 hand with Xauthority.

```sh
--harness "desktop=$PWD/target/harness/desktop-harness" \
--harness-env desktop=DISPLAY,XAUTHORITY,XDG_RUNTIME_DIR,DBUS_SESSION_BUS_ADDRESS,HOME,PATH \
--harness-policy 'desktop={"backend":"x11","read_only":true}'
```

For Wayland replace `DISPLAY,XAUTHORITY` with `WAYLAND_DISPLAY` and set
the corresponding backend. Include `SWAYSOCK` for Sway or
`HYPRLAND_INSTANCE_SIGNATURE` for Hyprland. Omit unset optional variables.
Pass `AT_SPI_BUS_ADDRESS` if the session overrides accessibility bus discovery.
The Docker wrapper supplies its own environment inside the guest.

## Policy and scope

- The default screen lock is `$XDG_RUNTIME_DIR/desktop.lock`. Set an absolute
  `screen_lock` for clients sharing another lock. A competing exclusive flock
  refuses the command immediately. The lease covers an entire operation and
  `screen_idle_ms` afterward (default 15000). Idle expiry invalidates earlier
  targets before the next command. Use `release` to close portal access too.
  This is cooperative exclusion. Physical mouse and keyboard users can still
  intervene.
- `read_only` refuses changes. `no_images` also blocks raw pointer and keyboard
  operations, which require a screenshot. `allow` limits access to exact
  app-reported AT-SPI names and disables screenshots, raw input and launch.
  App names are self-reported. Use container isolation for trust boundaries.
  `launch` lists permitted desktop file IDs and defaults to none. This
  limits direct launch and navigation calls only. Keyboard shortcuts,
  launchers and terminals can still run arbitrary programs as the desktop
  user. Even with `no_images`, accessible controls can change state.
  Use `read_only` for observation and isolate untrusted workloads.
- Accessible observations omit editable values and mask password-role
  controls. Other labels and unredacted screenshots can contain sensitive
  information. Avoid secrets in tool inputs and results.
- The `mutter-test` backend requires the disposable Docker display or a
  dedicated GNOME Wayland test VM marked by its hypervisor with the SMBIOS
  product name `Mensor-GNOME-Lab`. It uses Mutter's private session interfaces
  for unattended lab input. Never use this setting on a personal desktop.
  The `wayland` backend uses the public
  ScreenCast and RemoteDesktop portals, PipeWire and portal input events.
  A read-only Wayland session requests only ScreenCast. There is no silent
  fallback to Mutter or X11 when permission is refused. Only one selected
  monitor is supported. `x11` targets one native 24-bit X screen with XTEST.
- The Docker suite exercises a real private compositor and a simulated
  portal with real PipeWire frames. It does not exercise a human approving
  a GNOME or KDE permission dialog. The Debian image lists the runtime
  dependencies, including Python GI, GTK, AT-SPI, Pillow and python-xlib.

## Dedicated Hyprland and Sway guests

Use `backend: "hyprland"` or `backend: "sway"` only inside a trusted, dedicated
desktop session. These use Hyprland Lua dispatch or Sway IPC and direct
capture and input protocols. They skip portal consent and support
one unrotated output. Set the session environment (including
`WAYLAND_DISPLAY` and either `HYPRLAND_INSTANCE_SIGNATURE` or `SWAYSOCK`) before starting the
daemon. Keep the normal AT-SPI, GI and Pillow dependencies and add
`hyprctl` or `swaymsg`, plus `grim`, `wtype`, PyWayland and wlr-protocols. Generate the
virtual pointer bindings for the isolated system Python interpreter
during image provisioning, as root in the guest.

```sh
dst="$(python3 -c 'import site; print(site.getsitepackages()[0])')/mensor_pointer"
mkdir -p "$dst"
python3 -m pywayland.scanner -o "$dst" -i /usr/share/wayland/wayland.xml \
  /usr/share/wlr-protocols/unstable/wlr-virtual-pointer-unstable-v1.xml
```

- `windows` and `focus` use the compositor directly. Use `screenshot` for apps
  without an accessibility tree. `insert --frame ID --text TEXT` types into
  the focused surface with the input safeguards described below.
- `apps` lists up to 256 launchable entries. Explicit `launch_installed: true`
  permits **all** entries visible in the desktop application menu, including
  terminal emulators and user-installed launchers. This grants the effective
  power of the guest user. Leave this off on shared systems. Read-only and
  application-restricted policies still block launches.
- For changing displays, `allow_motion: true` on X11, Sway, Hyprland and
  the private Mutter fixture accepts changes
  affecting at most 0.5% of pixels for pointer actions without target checks. Input still needs an unconsumed frame,
  identical window, title and dimensions, and unchanged pixels within 12px
  of pointer targets. Small changes elsewhere can go unnoticed.

## Typing a line on X11 and private Mutter

Use `insert --frame ID --text TEXT` for a whole printable ASCII line.
For a terminal command, add `--submit` to send Return once. The backend
checks the line against the first X11 keyboard group before emitting XTEST
events. Use a standard US layout in the lab. It leaves the global keyboard
map and clipboard alone. Embedded control characters and unsupported
symbols are rejected before typing. For other text, use `type` with a
currently observed, editable AT-SPI field where available.

X11 checks real keyboard focus and the foreground window before
typing, between batches and before Return. After the initial title check,
an editor may retitle its window as it receives text only if the same
window and focused field can still be identified. The same rule applies
on private Mutter, Hyprland and Sway. Without a verified field, a title
change stops the insert.

Inserts have a 15-second budget including preflight. An in-flight input
operation can add latency. If time runs out or focus changes during entry,
the harness stops typing and withholds Return. Inspect the visible text
before proceeding. Input may be partial.

On the isolated Mutter backend, focus a terminal or editable field before
capturing the frame. The harness sends printable ASCII as keysyms in one
request without changing the clipboard. It rechecks the same active AT-SPI
window and focused control every 32 characters and before Return. A focus
change may leave partial text. Inspect the screen before continuing.
Portal Wayland does not support `insert`.

## Opening a website on the visible desktop

Use `navigate` to hand a URL directly to an installed desktop application.
Specify the browser explicitly. With `--app default`, GIO resolves the
desktop's default handler for the URI scheme. For a named browser,
choose a permitted desktop ID from `apps` (HTTPS
handlers have `web: true`). The entry must support URIs and advertise the
requested scheme. Read-only, launch and application restrictions still apply.
No keystrokes, screen capture or remote debugging are needed. The application
decides whether to open a new tab or window.

```sh
desktop-harness navigate --app default example.org
desktop-harness navigate --app firefox.desktop https://news.ycombinator.com
desktop-harness navigate --app google-chrome.desktop https://example.org/
desktop-harness browser_state
```

`requested` is the URL passed to the application. `navigation: submitted`
reports dispatch only. With automatic observation, images and target checks,
the harness watches for the handler's desktop ID or StartupWMClass and
checks the active document through AT-SPI for up to two seconds plus backend
latency. `url_matched` means the requested URL was observed in the focused
browser. This does not establish page load success. A dialog or alert can
still be present. `browser_focused` indicates missing or different URL
metadata, including redirects. `pending` indicates unconfirmed focus.
Both return `bound` with a receipt. Inspect `observed_url`, `browser_state`
or the screen before deciding what to do next. Never resend just to verify.

## Text observations and input feedback

`state` lists open windows and the focused ID without capturing pixels. The
IDs work with `focus`. Hyprland and Sway also report the current workspace, each
window's workspace, geometry in compositor coordinates, visibility and mode.
Use screenshot coordinates for pointer input. X11 uses the window manager.
Other Wayland sessions use AT-SPI, which may expose fewer windows. With an
application restriction only the matching accessible windows are returned.

`browser_state` inspects the active Chrome, Chromium, Brave or Firefox
window over AT-SPI. It returns the exposed tabs, selected state and visible
document controls. The URL comes from document metadata when available and
can be null. The adapter skips password controls and never reads address-bar
values. This does not enable a debugging port. Use an observed ID to
`activate` an actionable tab or control, or `type` into an editable field.
Document controls are tied to the observed page and its enclosing frames.
After navigation, get fresh IDs. When a blocking dialog is detected, use
`look` or a screenshot to inspect it before continuing.

`look` and `browser_state` return up to 128 controls and tabs combined.
`controls_clipped: true` means additional controls were omitted. The scan
continues past that limit to detect dialogs and ambiguous media players.
Only returned IDs can be used. The scan visits up to 2,048 nodes at most
24 levels deep with a 1.5-second budget. If it cannot finish, `truncated`
is true and all controls and tabs are read-only. Activation and editing
repeat the same scan and refuse an incomplete result.

When images are allowed, `document_text` can include up to 4096 characters
from showing static headings, paragraphs, list items and quotes within the
document bounds. Embedded objects may appear as ellipses. This is partial
text from the accessibility tree. With target checks and automatic
observations, `page` also returns available text alongside the new frame
after settling. It refuses known focused text inputs and terminals.

`media` requires target checks and unrestricted images. Use the `focused`
ID from a `browser_state` observation that reports `playback`. A window list
alone cannot authorize playback. The harness recognizes English Play and Pause
controls in a media element or alongside a visible seek slider in a panel.
It rechecks the focused window, document URL when available, and player
before pressing. Ambiguous players, dialogs and incomplete scans prevent
activation. The harness presses at most once and checks for the opposite
`available_action` on the same
player. This confirms a control change only. Buffering or playback errors
can still prevent the media from progressing.

On Hyprland and Sway, accessible actions check the compositor window and process.
When the same process exposes multiple windows, only a unique matching
title with active state qualifies. `wait` tolerates temporary focus gaps
and follows title changes in the same window by default. It stops if the
active window changes. It checks literal, case-sensitive accessible labels
and titles and can match terminal output when enabled. Omitting text watches
for focus, title, control or exposed terminal content changes. A prior
`look` or terminal observation provides a baseline. Otherwise the first
scan establishes it. A text match alone cannot prove command success.

With `auto_observe` and images enabled on X11, Sway or Hyprland, `wait`
also watches the native foreground window. A different window or an
unexpected title returns `changed` with a new observation. A matching
native title can finish the wait even if the accessibility tree is missing.
On these backends and private Mutter, expiry returns `bound` with the latest
screen when available.
When a terminal has no searchable output and there is no immediate match,
the harness returns `bound` with the screen without polling for output.
If `browser_state` cannot read a browser tree on these backends or private
Mutter, the same settings allow a screenshot with `bound` instead of a
successful page observation.

### Optional settings and inputs

- `terminal_text` opts into reading the focused terminal's AT-SPI Text
  interface with `target_checks` and unrestricted images. `look`, waits
  and terminal frames can include up to 24 lines and 4096 characters from
  the terminal viewport. Missing or unstable bounds, ambiguous focus and
  dialogs can prevent extraction. Terminal output may contain secrets and
  becomes part of the model history. Leave this off on sensitive sessions.
- `wait_limit_ms` caps each label wait at the smaller of the requested
  timeout and the session limit (100–15000 ms, default 15000). The final
  accessibility scan and screen capture can add latency.

- `target_checks` opts a dedicated X11, Hyprland or Sway session into checks specific to the
  action. `key` requires a fresh frame for plain keys and chords alike.
  Chords recheck the foreground, title, focused field and visual content.
  A known nonterminal input can use its identity and foreground for plain
  keys and typing. With no identified field, keyboard input requires a
  visual check with the same motion limit as a terminal.
  A focused terminal also requires a visual check, as programs can change
  within one terminal widget. On X11 the check uses the client rectangle
  when fully on screen and requires unchanged bounds. Without usable bounds,
  the check covers the entire screen, so unrelated changes can invalidate
  a frame. With `allow_motion` the terminal check tolerates a change confined
  to 16×32 pixels for a blinking caret. Other
  small changes confined to that area can also pass.
  Screenshots report `input_role: "terminal"` when detected.
  Pointer actions
  check the foreground, resolution and a 16px margin around the target, including
  the rectangle between drag endpoints. Changes elsewhere can go unnoticed.
  These checks cannot make input atomic with a physical user's actions.
- `auto_observe` refreshes state after launch or focus, the accessibility tree
  after an accessible action, and the screenshot and state after raw input.
  On X11, Hyprland and Sway, launch, navigation and focus also return a new frame when
  capture is allowed.
  After clicks and scrolls the harness samples the target region and
  foreground while changes settle. Focus, key and opening actions
  sample foreground identity and title. Page keys also sample the screen
  for scrolling. The probe budget is 700 ms for paging, 450 ms for launch
  and 320 ms otherwise, plus backend latency. `settling: true`
  indicates that stability was unconfirmed. Inspect again before acting.
  Copy the short decimal reference including its leading `f` exactly from
  the latest `frame` field. Each frame is single use and expires with the
  screen lease. The harness checks input focus before and after capture
  when target checks are enabled. If focus changes between listing windows and taking the
  screenshot, the harness drops the old IDs and reports `settling`.
  A successful action stays sent if the follow-up observation fails.
  Check the result
  before attempting the action again. If the frame or target changed before
  delivery on X11, Hyprland, Sway or private Mutter, automatic observation
  returns `changed` with `input_sent: false` and a replacement frame when
  possible. Inspect it before choosing a new action. Lock and policy
  refusals never trigger capture.
- `image_size` sets the default longest edge, including automatic frames.
  An explicit screenshot size overrides it for that call. `compact` keeps
  structured facts while shortening the text view for JSON consumers.
- `insert --submit` includes Return after a single line and another foreground
  check. If that check fails, the text has already been sent. Inspect the
  result before continuing. On Hyprland and Sway, submitted lines,
  terminal input and input without a verified text field go through
  wtype in batches of up to 128 characters. The harness checks focus
  between batches and before Return.
  Long or multiline text without `--submit` can use a temporary clipboard
  selection only in a verified AT-SPI entry or text field, when the seat
  has an empty clipboard and PyWayland supports ext-data-control-v1.
  Otherwise single lines use wtype. Multiline input requires the clipboard
  path. Other clients may read or retain the selection. Avoid sensitive data.
