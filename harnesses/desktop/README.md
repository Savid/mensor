# desktop-harness

One desktop behind the [harness contract](../kit/HARNESS.md): its accessibility
tree, screenshots, and the pointer and keyboard. The Rust daemon owns the
session, the schema, the timeouts and the screen lock. It runs one private
helper: Python 3 on Linux, a [Swift program on a Mac](macos/README.md).
Without a `backend` in its policy it opens nothing.

## Try it in a container

`make test-desktop` builds and tests X11 and headless Mutter in Docker. For a
desktop that stays, from the workspace root on Linux with Docker, Cargo, jq and
GNU tar:

```sh
lab="$PWD/harnesses/desktop/docker"
export DESKTOP_CONTAINER=$("$lab/run.sh" x11)       # or wayland
"$lab/desktop.sh" look
"$lab/desktop.sh" --json screenshot | jq .facts
docker stop -t 2 "$DESKTOP_CONTAINER"
```

`docker/arch/run.sh build` makes a larger image with Firefox, Thunar and
terminals, and `docker/arch/run.sh PROFILE` starts it:

| Profile | Desktop | Network |
| --- | --- | --- |
| `xfce` | Xfce on X11 | none |
| `gnome` | GNOME Shell on headless Mutter | none |
| `sway` | Sway, headless | none |
| `xfce-web` | Xfce on X11 | public web only, through a filtering gateway |

Containers mount nothing of the host's, run unprivileged on a read-only root and
forget everything when stopped. `desktop.sh` is an ordinary harness to a hand:

```sh
mensor hand --mind lab --hand desktop-lab --capabilities '' \
  --harness "desktop=$lab/desktop.sh" \
  --harness-env desktop=DESKTOP_CONTAINER \
  --harness-policy 'desktop={"launch":["org.gnome.TextEditor.desktop"]}'
```

Give each hand that works at the same time a container of its own.

## Run it on a real desktop

Use a dedicated machine, guest or user. Whoever drives the harness can do what
that desktop's user can.

1. Build it with `cargo build --locked --profile harness -p desktop-harness`.
   It is `target/harness/desktop-harness`.
2. Install what its backend needs, for the system's `/usr/bin/python3`:

   | Backend | For | Needs |
   | --- | --- | --- |
   | all | | PyGObject, Pillow, AT-SPI (`at-spi2-core` and its typelib) |
   | `x11` | any X11 session | python-xlib |
   | `sway`, `hyprland` | a dedicated session | `swaymsg` or `hyprctl`, `grim`, `wtype`, PyWayland, the pointer bindings below |
   | `wayland` | GNOME, KDE and others through the portal | GTK 4's typelib, `gst-launch-1.0` with the PipeWire and good plugins |
   | `mutter-test` | the containers, or a GNOME guest whose SMBIOS product name is `Mensor-GNOME-Lab` | as `wayland` |
   | `macos` | a Mac | [its own README](macos/README.md) |

3. Turn accessibility on in the session, or browsers and Electron applications,
   such as VS Code, show no controls and do not say that they have the keyboard.
   Start Chromium and Electron after that. It is off again after a logout.

   ```sh
   gdbus call --session --dest org.a11y.Bus --object-path /org/a11y/bus \
     --method org.freedesktop.DBus.Properties.Set org.a11y.Status IsEnabled '<true>'
   ```

4. Start the hand inside the session and pass on the variables that lead to it,
   since a hand clears a harness's environment:

   ```sh
   --harness "desktop=$PWD/target/harness/desktop-harness" \
   --harness-env desktop=DISPLAY,XAUTHORITY,XDG_RUNTIME_DIR,DBUS_SESSION_BUS_ADDRESS,HOME,PATH \
   --harness-policy 'desktop={"backend":"x11","launch":["firefox.desktop"]}'
   ```

   On Wayland pass `WAYLAND_DISPLAY` and `XDG_CURRENT_DESKTOP` in place of
   `DISPLAY,XAUTHORITY`, with `SWAYSOCK` for Sway or
   `HYPRLAND_INSTANCE_SIGNATURE` for Hyprland. Leave out what is not set.
5. Ask it for `status`. It says whether it can capture and send input, how many
   accessible windows it finds, whether accessibility is on, and which program,
   module or bus is missing.

Sway and Hyprland need bindings for the virtual pointer, made once as root:

```sh
dst="$(python3 -c 'import site; print(site.getsitepackages()[0])')/mensor_pointer"
mkdir -p "$dst"
python3 -m pywayland.scanner -o "$dst" -i /usr/share/wayland/wayland.xml \
  /usr/share/wlr-protocols/unstable/wlr-virtual-pointer-unstable-v1.xml
```

On Debian this also takes `python3-cffi-backend`, `pkg-config` and
`libwayland-dev`, and the last file from the
[wlr-protocols](https://gitlab.freedesktop.org/wlroots/wlr-protocols) repository.

The portal asks a person for permission at the first screenshot, and again
after `release`, `stop`, a locked screen or a change of the monitor's mode. Pick
one monitor and turn on **Allow Remote Interaction**, which is off to begin with.

Keys go to the window with the focus, even on a monitor that is not shared. The
portal does not say where a window is, so each frame names it, in `focused_app`
and `focused_title`: check that the picture shows it.

To be asked once, name a file for the permission in the policy, in a folder that
exists: `"remember_consent": "/home/me/.local/state/desktop-consent"`. The dialog
then has **Remember This Selection** ticked. The permission is to see the screen
and to use the pointer and keyboard, and a program of the same user that takes
the file has it too. It outlasts a locked screen and a crash. The dialog comes
back once the person stops the sharing from the top bar, which deletes the
permission, or if a start fails or the file is gone. With `read_only`, a change of
the monitor's mode, scale or place looks the same as that stop. If the file could
not be written, `status` and each frame say so in `consent_error`.

`"video": "/run/user/1000/desktop-video", "video_viewer": PID` in the policy, on
`wayland`, makes a socket on which that one process gets the shared monitor as raw
H.264 (Annex B), from a whole picture on: at most 1280 pixels and 15 pictures a
second, about 2 Mbit when much moves. The pointer is not in it. It needs no
permission of its own, and nothing is stored.

- **The socket** is there from the first `status` or `screenshot` until `release`,
  `stop` or the viewer's own end, and is for one session: another that names it is
  refused while it is in use. After a `release` the viewer connects again.
- **The video** begins with the first screenshot, and ends when the viewer leaves or
  the monitor is no longer shared. One picture comes at least every fifth of a second.
- **Screenshots** meanwhile are the video's own pictures, and never one painted before
  the request: on a still screen that takes up to a quarter of a second.
- **It takes** PipeWire 1.6, `openh264enc` (GStreamer's bad plugins), the `GstVideo`
  typelib, and some 15% of a processor core for a 4K monitor on which text scrolls.

## What each backend can do

| | X11 | Sway, Hyprland | Portal | mutter-test | macOS |
| --- | --- | --- | --- | --- | --- |
| Monitors | all | all | the one shared | one | the main one |
| `insert` | printable ASCII | any text | printable ASCII | printable ASCII | one line of any text |
| `key` with Shift | yes | not to GTK applications, which ignore `wtype`'s | yes | yes | yes |
| `focus` | yes | yes | if the application takes it | as portal | yes |
| `close` | yes | native tiled windows | no | no | yes |
| Checked before input | window, field | window, field | window, field, where the application reports them | window, field | window, field |
| `drag` | yes | yes | yes | yes | no |

`insert` types keys. Where it takes only ASCII, give other text to `type`, on a
control marked `editable`. X11 types in the first keyboard layout and refuses
under another.

The portal checks more, before a line, after every 32 characters and before
Return, so up to 32 can go astray if the focus moves:

- The application reports the field or terminal, which still has the focus. GNOME
  Shell's own dialogs, search and menus get no line, nor does an X11 application
  whose title bar GNOME draws.
- The window has the same title when Return is due, or is a terminal.
- Every layout the person can switch to types the line with the same keys.
- Caps Lock is off, on a keyboard with a light for it.
- No ibus source is among GNOME's input sources, and Fcitx 5 is not running.

A line or a key goes only if the whole screen looks as the picture showed it,
but for a caret; only `Super_L`, and outside a field `Tab`, `Page_Up`, `Page_Down`
and `page`, go while something moves. Those four need the same control to have the
focus. So cover a video or a clock before typing. Clicks and scrolling look only
at their own place.

A shortcut is refused if a layout the person can switch to lacks its key, as
`ctrl+w` with a Russian one. A line is refused in a password field, and where a
window has more than 2048 controls in sight or takes over 0.5 s to search: use
`type` there, on a control from `look`.

What it cannot tell:

- what the person types meanwhile, and which keys they hold down;
- that an application claims a focus it has lost;
- that the focus moved between two windows that accessibility does not read, one of
  them on a monitor not shared: `focused_app` is null then;
- that a window takes `Super_L` for itself, such as a virtual machine's.

Only GNOME's portal has been tried.

## How it works

`schema` lists the commands with their fields. The shape of a session:

- **Look.** `look` reads the window in front, `browser_state` the page in a
  Chrome, Chromium, Brave or Firefox, `state` the windows. Each line has an ID
  for `activate`, `type`, `focus` or `close`. IDs last until the next input or
  `wait`. An ID stands for a control's own name, state and window, not for the row it is in.
- **See.** `screenshot` returns an image and a `frame`, which every pointer and
  keyboard command needs. Coordinates are pixels of the returned image. A frame
  is good for one input, which returns the next.
- **Act.** Just before input the harness checks that the same window is in
  front and under the pointer, that the same field has the keyboard, and that
  the target looks as it did: 16 pixels around a click, the rectangle a drag
  spans, and for Return, a chord, a terminal or an unknown field everything but
  a caret. The portal and mutter-test do that for nearly every key and line, as
  above. A change anywhere else goes unnoticed, such as another question above
  the button a click is for. If the target changed, it sends nothing and answers
  `changed` with `input_sent: false` and a new frame. Through the portal it
  answers `refused`: take another screenshot. It cannot make the check and the
  input one step, so a person at the same desktop can still get between.
- **Check.** An action reports that it was sent, not that it worked.
  `settling: true` means the screen was still moving. An error that says
  something *may* have been sent means look first: nothing is ever sent twice.

A tree that could not be read to its end is marked incomplete and its controls
are read-only, since a dialog may be in the part not seen. The values of fields
and password controls are not read, but a browser can put a field's value into
the name of the label around it. Text from the screen is shown after a `|`.

On GTK 3, a dialog that `activate` opened needs the session that opened it, until
[a fix in at-spi2-core](https://github.com/GNOME/at-spi2-core/commit/1049c27bdc01b0992d4c18d7cda3f5e564b2a004)
is released. A person can answer it after `release`, but answer it before `stop`,
or the application can freeze.

`wait` ends when a title, label or terminal shows the text, or, without a text,
when anything changes. It also ends at another window or a dialog the caller has
not been told of, and an application that answers slowly can add seconds. `navigate` opens a URL once and answers `url_matched` when the
browser reports it, which does not say that the page loaded. `close` asks
windows to close, one by one, and stops at the first that does not.

## Policy

| Field | Meaning |
| --- | --- |
| `backend` | Which desktop. Without it nothing opens. |
| `read_only` | No input, focus, launches or closing. |
| `no_images` | No screenshots, so no pointer or keyboard, and no text from terminals or pages. Accessible controls still work. |
| `allow` | Only these applications, by the name they give AT-SPI. No screenshots, raw input or launches. Not on macOS. |
| `launch`, `launch_installed` | The desktop files or bundle IDs that `launch` and `navigate` may open, or all in the menu. None by default. |
| `remember_consent` | Portal only. The file that keeps a person's permission to see and control the screen. Without it each session asks. |
| `video`, `video_viewer` | A socket that gives the shared monitor as video, and the process that may watch. Both or neither, on `wayland`, and not with `allow` or `no_images`. |
| `screen_lock` | The lock file sessions on one screen share. Default `$XDG_RUNTIME_DIR/desktop.lock`. |
| `screen_idle_ms` | How long an idle session keeps the screen, its frames and its IDs. Default 60 s. |
| `wait_limit_ms` | The longest a `wait` may take. Default 15 s. |
| `image_size` | The longest edge of a screenshot. Default 1600. |

These limit the harness, not the desktop. Applications name themselves, and
keys, clicks and controls can start any program a menu or a terminal can. Use a
container or a guest as the boundary. Screenshots, labels and terminal text
become part of the model's history, whatever they show.

Another session that has the screen refuses a command at once. `release` gives
the screen up early. Neither it nor `stop` closes a window.
