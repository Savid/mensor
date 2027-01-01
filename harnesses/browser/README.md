# browser-harness

A headless Chromium behind the [harness contract](../kit/HARNESS.md). The
daemon owns the browser and drives it over CDP on a pipe. The caller reads a page as its accessibility tree, one line
an element, and acts on the refs it marks. An action answers with what it changed.

```sh
browser-harness open https://example.org       # the page as text, each actionable element [rN]
browser-harness find 'learn more'               # the lines that hold a text, with their refs
browser-harness click r23                       # click, wait for what it loads, show what changed
browser-harness type --ref r3 --submit pear     # replace a field's text, press Enter
browser-harness wait --text 'Results'           # until the page's text holds it
browser-harness screenshot --full               # a PNG, long edge at most 1568 px
browser-harness eval 'document.title'           # run JavaScript, its value as JSON
browser-harness stop                            # closes the browser and the daemon
browser-harness schema                          # every command, its bounded input, and the policy
```

With `--json` every reply is the contract's envelope. `view` is what the caller reads: a header with the tab, its title
and URL and any notes since the last view (downloads), then the page or what changed in it. `facts` holds `tab`, `url`
and `title` (`Known`: `seen`, or `remembered` when the page could not be read after an action), `status`, `loading`,
`dialog`, `notes`, `opened` (tabs an action opened), and the page's `refs` and `lines`: which are shown (`from`,
`shown`), how many are new or gone (`changed`), or how many hold a text (`found`). `trace` holds the navigations,
inputs, tabs opened, dialogs, downloads and browser restarts on the way. Screenshots are in `media`.

A real reply, from `browser-harness --json open https://example.org`:

```json
{"code":0,"view":"tab t1: \"Example Domain\"\nurl: https://example.org/\n- text: This domain is for use in documentation examples without needing permission. …\n- link \"Learn more\" [r23] -> https://iana.org/help/example-domains\n",
 "facts":{"dialog":null,"from":0,"lines":7,"loading":false,"notes":[],"opened":[],"refs":1,"shown":7,"status":200,"tab":"t1","title":{"at":450,"source":"seen","value":"Example Domain"},"url":{"at":450,"source":"seen","value":"https://example.org/"}},
 "stopped":{"reason":"done","detail":""},
 "trace":[{"ms":293,"event":"started","text":"/usr/bin/google-chrome-stable"},{"ms":294,"event":"navigate","text":"https://example.org"}],
 "media":[]}
```

## Commands

| Command | Input | Stops with |
|---|---|---|
| `open` | `url` (operand, any scheme; with the policy `secrets`, only `http://` and `https://`), `new_tab`, `timeout_ms` | done once loaded; error (it could not be loaded); changed (a dialog); bound (still loading: 5 s after its document was read, at most) |
| `tabs` | | done; starts no browser |
| `tab` | `id` (operand) | done, once a tab a page has just opened shows its document; bound (it has not within 20 s); refused (no such tab) |
| `close` | `id` (operand, the current tab unless given) | done; after the current one, none is |
| `snapshot` | `from` | done |
| `find` | `text` (operand) | done, with the lines that hold it, or saying that none does |
| `click` | `ref` (operand; an option of a select is selected, or in a `multiple` one turned on or off), `timeout_ms` | done; changed (a tab opened or closed, a dialog, the page asks for a file); bound; refused (a ref not in the last snapshot of this document, or disabled, or where it may change a secret: see A secret) |
| `type` | `text` (operand), `ref`, `append`, `submit`, `timeout_ms` | as `click`; changed (typed, but Enter not pressed: the focus had moved); refused for what takes no text, when the page moves the focus away, where it would leave a part of a secret (see A secret), and for a value a date, time, colour or range does not take |
| `upload` | `paths` (operand), `ref` (a file input; without it, the one the page last asked with), `timeout_ms` | as `click`; refused (no such file, or the current page asks for none; an input that is disabled, or takes one file or a folder). Not with the policy `secrets` |
| `key` | `key` (operand), `modifiers`, `timeout_ms` | as `click`; refused where it would leave a part of a secret (see A secret) |
| `scroll` | `px` (600), `up`, `ref` | done, with `facts.scroll`; refused where it would change a secret (see A secret) |
| `screenshot` | `full`, `ref` | done, with one PNG (JPEG past 4 MiB); refused while a dialog is open |
| `back`, `forward` | `timeout_ms` | done; refused (no page there) |
| `wait` | `text`, `gone`, `timeout_ms` (5000) | done, saying which; changed (no target: once the page is not as the last reply showed it, at once if it is not already); bound |
| `dialog` | `accept`, `text`, `timeout_ms` | done; refused (no dialog open) |
| `eval` | `js` (operand), `timeout_ms` | done; error (it threw); bound (still running: it is stopped). Not with the policy `secrets` |
| `field` | `ref` (operand) | done, with `facts.field`, `facts.mark` and a picture; changed (the page did meanwhile); refused (in a frame, or the page shows a secret, or may). Only with the policy `secrets`. See A secret |
| `fill` | `mark`, `site`, `secret` (8 characters at least), `timeout_ms` (10000) | done; changed (the page kept it, opened a dialog, or before Enter moved the focus, changed where the form sends it or was seen to go elsewhere); error or bound (it may have been used); refused (anything `field` told has changed: nothing was filled in). Only with the policy `secrets` |
| `stop` | | done: closes the browser, then the daemon |

Exit codes: 0 done, 2 changed or bound, 3 ended, 64 refused, 1 error.

A page's JavaScript dialog (`alert`, `confirm`, `prompt`, `beforeunload`) holds up the page. The action that set it
off stops `changed`, and the dialog is in `facts.dialog` and the view until the caller answers it with `dialog`: any
other action on that page is refused, since it would only wait. The harness never answers one itself. One in a tab the
page opened holds up the page too: `tabs` shows which.

An action on a page that does not answer, as one whose script never ends, is bound at its time (`timeout_ms`, or 20 s).
One whose page still loads then takes up to 2 s more to show what there is. `close` closes a tab that never answers.

An action waits for a page it loads. It also waits for what the page's scripts ask for in the first 400 ms, 1.5 s at most,
and for the page to draw it, as an app that changes its page without loading one does. When something is still being
fetched after that, the detail says so, and `wait` with no target shows what it brings.

A click goes to the middle of its element, as a pointer would, and follows one that moves as the pointer comes. When
something else is on top there, the detail says what took it. An element no click can reach, such as one placed off the
page, is refused.

`type` puts the text in at once, as a paste does, and says what the field holds if that is not it: a field that reads keys
takes them from `key`, one at a time.

The snapshot is of the whole page, a long text on several lines and a name cut at 200 characters; past 24 KiB it is cut,
and `from` shows the rest. What a page says twice is shown once, an address of its own site begins with its path, and a
plain element that shows a hand under the pointer is `clickable`, with a ref. An item with one element in it is one line,
`listitem > button "Save" [r7]`; after a colon, as in `listitem: Apple`, is the page's own text.

After an action, `wait` or `scroll`, only the lines that are new (`+`) or gone (`-`) since the last reply are shown,
wherever they are, each under the elements it is in and after the number of its line, for `from`. A line in a row or an
item of a list comes with the rest of it:

```text
what changed since the last reply, + new and - gone (snapshot shows all 906 lines):
@ line 91
  - table
    - row
      - cell "Person 18"
-     - cell "Waiting"
+     - cell "Approved"
@ line 904
+ - dialog "Confirm"
+   - button "Yes, delete" [r2719]
```

`= 4 more in it as before` counts what stayed in a list whose items came or went. What a menu hid is told against the
reply before it opened, and says so. Changes too many to tell are said to be, and the page is shown from where they
begin. A page at another address, and one that this would not make 1 KiB shorter, is shown as `snapshot` does.

`wait` looks in all of the page, uncut, as a person reads it, in capitals or not: `Total: 42 items` is found though the 42
is bold, and a role is no text. With no target it ends at a change, or once a download has. `find` looks in the
snapshot's lines, roles and addresses and all, and follows a text from one line into the next.

What a frame (`iframe`) shows is under its `Iframe` line, frames in it too, and every command acts on its elements as
on the page's; `eval` runs in the page itself. A frame of another site has refs such as `f2r15`. One that does not
answer within 1 s, or 2 s for all of them, is shown as `(this frame could not be read)`, and `wait` calls no text gone
until it can be. One the browser keeps from assistive tools is not read at all, as under `aria-hidden` or behind a modal
`<dialog>`. An action does not wait for what a frame loads: `wait` for what it is to show.

## A secret

A caller can log a mind in without the mind ever holding the password. This holds only if the caller:

- starts the daemon with the policy `secrets`. `field` and `fill` are there only then. `eval` is not, and `open` takes
  only an address that begins with `http://` or `https://`, so the mind can run no script of its own in a page. Nor is
  `upload`, as a page may show the file it is given: a password's, say, or a profile's cookies;
- offers its mind neither `field` nor `fill` (`schema` marks them `"offered": false`; a hand leaves them out), and lets it
  run no program and read no file as the daemon's user: one that does can ask the daemon itself
  ([security.md](../../docs/security.md));
- looks at what `field` tells before it gives a secret: that `site` is the one the secret is for, `secure`, `password`
  and `visible` are true, `covered` is null, and `sends` names only sites it trusts. `fill` holds the page to all of it,
  but judges none of it;
- fills in only what is hard to guess, such as a password a generator made. A mind can type its guesses into a page, and
  the one that comes back blanked is right. So `fill` takes no secret under 8 characters, but a PIN of 8 digits or a
  common password is still found.

1. `field` gives the field the focus and says what the browser itself knows, whatever the page claims: `site`, `url` (cut
   at 200 characters), `secure` (Chrome's own word for the connection, certificate included), `password`, `visible`,
   `covered` (by what, though it may let the pointer through) and `sends`, every site its form's address and buttons
   name; none when it is in no form, as then only a script can send it. The picture and `box` show where it is. A field
   in a frame is refused, as is one on a page of no site, such as one in a sandbox.
2. `fill` takes the `mark`, the `site` that was approved and the secret, with `request -`. If anything `field` told is no
   longer so, nothing is filled in. The last look and the filling are one step that no script of the page's comes between.
   A mark is good once, and no browser gives it again.
3. `fill` presses Enter, unless the page has by then changed its address or where the form sends it, and answers once the
   page is done with the field: it went, was emptied, or after `timeout_ms` is emptied by the harness. However `fill`
   ends, the secret is taken out of the field, and of one the page put in its place, before anything else is done on that
   page. Under a dialog, as dots, it waits for `dialog`. An `error` or a `bound` after it was put in says that it may have
   been used. A page seen to have gone elsewhere before Enter was sent is `changed`, as it may have sent it or not. One
   that went by itself in the instant before Enter reached it can, rarely, be `done`.

From then on, until the daemon ends, it is `[secret]` in all the browser says: as it is, in JSON, as a script writes it
(`\x26`), percent-encoded once or twice, or in base64 with whatever is beside it. A page that says it, or holds it in an
input, is not pictured: `screenshot` and `field` are refused. So they are when not all of the page could be read, such as a
frame that does not answer.

A part of a secret is not known for one, so the mind cannot make one. While what has the focus holds a secret, or cannot be
read, `key` takes only Tab, Escape and, in a field of one line, Enter. `type` takes the place of all an input holds, but adds
nothing to it (`append`), and changes no other element that holds one. An input of numbers that holds one is not clicked, nor
is anything scrolled while it has the focus: either may count it up or down. And once a secret was filled in, `key` copies,
cuts and pastes nothing (`ctrl` or `meta` with `c`, `x` or `v`).

What is not covered:

- A page is given the secret, so its scripts may send it anywhere.
- A page may show it, in text and in a picture, in a way this does not know: backwards, in capitals its style sheet makes
  (`text-transform`), with something between its letters, split over several elements, in hexadecimal, as HTML (`&amp;`),
  percent-encoded three times, or encoded in two of these ways, such as JSON in an address. A number past 16 million is
  told rounded by an input of numbers and by a slider, which is known only of digits alone: not of one with a point,
  one that begins with a zero, or a very long one.
- A page's own script may move the focus as a key goes down, into a field that holds a secret, or count a number that is one
  up or down by a button: a part of it, or the next number, is then not known for one.
- A picture may show it where its text is not read: in an image or a canvas, and, if the page keeps them from assistive
  tools, in a frame, in the text of a web component or in what the style sheet adds (`content`).
- What is blanked is forgotten with the daemon, which `stop` ends: with a `profile`, what a page stored may show in the next
  one, so keep `stop` from the mind too, or use no `profile`.

## Policy

`--policy JSON|@FILE` is fixed when the daemon starts (`schema` prints its schema):

| Field | Means |
|---|---|
| `downloads` | A directory downloads go to. Without it, `<session>/downloads`. |
| `profile` | A profile directory that outlives the browser: cookies and logins. Without it, each browser gets a new profile under the session directory, removed when it stops. |
| `secrets` | True when the caller fills in secrets its mind must never see: there are `field` and `fill`, but no `eval` or `upload`, and `open` takes only `http://` and `https://`. See A secret. |

### Sessions

`schema` reports `"sessions"` under the `--policy` it is given. With no `profile` it is `independent`: each daemon
starts its own browser with a temporary profile under its own session directory, so two sessions cannot interfere.
With a `profile` it is `shared`: two daemons on one persistent profile collide, as Chromium locks a profile to one
browser, and they would share cookies and logins.

## How it works

- **The browser.** `CHROMIUM_BIN`, or the first `chromium`, `chromium-browser`, `google-chrome-stable`,
  `google-chrome` or `chrome` on `PATH`. It starts on the first command that needs it, `--headless
  --remote-debugging-pipe`, in a process group of its own, and starts again on the next command if it dies (the
  reply's trace says so). Giving a child fds 3 and 4 takes `unsafe` in Rust, so the pipes are `sh`'s standard input
  and output and `sh` moves them: `exec "$0" "$@" 3<&0 4>&1 </dev/null >/dev/null`; paths reach it only as positional
  parameters. It gets the daemon's whole environment. `stop` asks it to close, then `kill -9 -- -PGID` ends what is left of its
  group. Its own files are in `<session>/browser`, made 0700, new at each start and removed when it stops,
  or by the kit when the daemon is killed.
- **CDP.** A writer thread fed by a channel, so a request never blocks on a full pipe, and a reader thread that
  splits NUL-ended messages in linear time. Requests are typed: each names its method and its answer's shape.
- **The hook.** Every event is first handled on the reader thread, before any action sees it: tabs, documents (a
  ref belongs to one document's loader), dialogs and downloads. It never waits for the browser: setting up a new
  target, which needs answers, runs in a short thread of its own.
- **Its own scripts** run in an isolated world of each document, where a page that gives `Node` or `innerWidth` another
  meaning gives them none. Only `eval` runs among the page's.
- **Targets.** `Target.setAutoAttach` with `waitForDebuggerOnStart` and `flatten`, on the browser and on every page,
  iframe and worker it attaches, so every tab is seen before it runs.
- **Frames.** A frame of the page's own site is read through the page's session. One of another site is a process, so
  a target and a session, of its own: its node ids mean nothing in the page's, which is why its refs carry a number,
  another for each document it shows. Where an element is in it is carried out through each frame's own box, transforms
  included. Clicks and keys go to the page, and the browser passes them on: to where it last drew the frame, so nothing
  is pressed until the element says the pointer is over it.
- **Downloads** are saved under their id in a folder of the session's own in `<downloads>`, then moved into the
  directory under their own name (`name (2)` if it is taken). The next view notes one that has begun, one that failed,
  and `downloaded: ` with the path of one that is saved.
- **`eval`** awaits a promise, and runs in a block, so what it declares with `let` or `const` is gone after. A script still running at its
  bound is stopped (`Runtime.terminateExecution`), so the tab answers the next command; what it left to a timer or a
  promise may go on.
- **Waiting** is on events: a load is the load of the navigation's own loader; a move within a
  document counts; history restored from the back-forward cache waits on a promise for `load`; `wait` waits on a
  `MutationObserver` promise between reads, for 500 ms at most, since a value a script sets or a shadow root tells it
  nothing; a scroll waits two animation frames (`--disable-smooth-scrolling`).

## Building

From the repository's root:

```sh
cargo build --profile harness --locked -p browser-harness   # target/harness/browser-harness
CHROMIUM_BIN=/usr/bin/google-chrome-stable make check-harnesses
cargo build --profile harness --locked -p browser-harness --target x86_64-unknown-linux-musl   # static
```

`--release` is the workspace's release profile, built for size (opt-level `"s"`); a harness's binary is built with
`--profile harness` (opt-level 3), as `make build-harnesses` builds them all.

Dependencies: std, serde and serde_json, `harness-kit`, and `rustix` (`process`), to end the browser's process group
without `unsafe`. The browser end needs `sh` at run time. The
tests drive a real Chromium (`CHROMIUM_BIN`) against a site served on 127.0.0.1, check the built binary with harness-kit's conformance checker, and compare the recorded form's snapshot
with `tests/goldens` (`GOLDENS_WRITE=1` rewrites it). Without `CHROMIUM_BIN` the browser tests fail.
