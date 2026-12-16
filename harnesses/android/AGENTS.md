# android-harness

Follow harness-kit's `HARNESS.md` and `AGENTS.md`: mechanism, not policy; stop when a decision might change; bound
every input and every wait; no `unsafe`, no `unwrap` or `expect` outside tests; no polling but `wait`'s views, which
Android gives nothing to block on (with the helper, a `wait` with no target blocks on its accessibility events
instead).

The policy is the caller's: deny and allow lists arrive with `--policy` when the daemon starts, a request's own lists
only narrow them (harness-kit merges the two), and `src/guard.rs` enforces what applies on every read and act. Never add a default list, and never read or capture anything the guard has not passed. Fixtures and
goldens hold no real screen text: every text, description and hint is a placeholder.

| File | What |
|---|---|
| `src/lib.rs` | The commands, their specs, the session the bounded loop drives, the element table, the facts |
| `src/guard.rs` | The policy: deny and allow lists, the shade, keyguard, recents, launcher menus, Settings pages, quiet settings |
| `src/device.rs` | The device through `/system/bin`: window, elements, capture, settings, home app, fragments, acts |
| `src/run.rs` | Running a tool with a time limit and a cap on its output, into a reused buffer |
| `src/window.rs` | `dumpsys window -a`: focus, the app in front, visible windows, and lists that cannot be trusted |
| `src/tree.rs` | `uiautomator dump`'s XML: the elements, which to show, and their lines |
| `src/page.rs`, `src/page.js` | Chrome's page, read-only through its DevTools socket: the one check of what may be sent, three reads, the harness's own script in an isolated world |
| `src/net.rs` | Chrome's traffic, recorded watch-only by a thread while Chrome is in front, through one browser connection: the tab in front and each new tab held at its start until watched, never incognito; the store on disk; `net`'s lines |
| `src/reader.rs` | The helper run by `app_process`: reads, injections, waits for the screen, settings, service dumps, JPEGs, the panel's power; its protocol, and starting it again |
| `helper/` | The helper's Java, `build.sh`, and the built `reader.jar` the binary carries |
| `src/image.rs`, `src/deflate.rs` | The raw `screencap` frame, shrinking it, PNG, zlib and base64 (the fallback when the helper takes no JPEG) |
| `src/units.rs` | Screen units: the pixels of a full screenshot, longer edge at most 1568 |
| `src/fake.rs`, `src/tests.rs` | A fake phone that moves between screens, and the harness against it; goldens in `tests/goldens` |
| `tests/binary.rs` | The built binary: conformance, and a request off a device |

Gates: `make check-harnesses` from the repository's root.
