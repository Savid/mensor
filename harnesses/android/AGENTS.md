# android-harness

Follow harness-kit's `HARNESS.md` and `AGENTS.md`: mechanism, not policy; stop when a decision might change; bound
every input and every wait; no `unsafe`, no `unwrap` or `expect` outside tests; no polling but `wait`'s views, which
Android gives nothing to block on (with the helper, a `wait` with no target blocks on its accessibility events
instead).

The policy is the caller's: a deny list arrives with `--policy` when the daemon starts, and `src/guard.rs` enforces it
on every read and act. Never add a default list, and never read or capture anything the guard has not passed. Fixtures and
goldens hold no real screen text: every text, description and hint is a placeholder.

| File | What |
|---|---|
| `src/lib.rs` | The commands, their specs, the session the bounded loop drives, the element table, the facts |
| `src/guard.rs` | The policy: the deny list, on every read and act |
| `src/device.rs` | The device through `/system/bin`: window, elements, capture, settings, home app, fragments, acts |
| `src/run.rs` | Running a tool with a time limit and a cap on its output, into a reused buffer |
| `src/window.rs` | `dumpsys window -a`: focus, the app in front, visible windows, and lists that cannot be trusted |
| `src/tree.rs` | `uiautomator dump`'s XML: the elements, which to show, and their lines |
| `src/page.rs`, `src/page.js` | Chrome's page, through its DevTools socket: three reads, the harness's own script in an isolated world |
| `src/net.rs` | Chrome's traffic, recorded watch-only by a thread while Chrome is in front, through one browser connection: the tab in front and each new tab held at its start until watched; the store on disk; `net`'s lines |
| `src/screen.rs` | Display leases, bounded retry reservations and releasing the reader before handoff |
| `src/reader.rs` | The helper run by `app_process`: reads, injections, waits for the screen, settings, service dumps, JPEGs, the panel's power; its protocol, and starting it again |
| `helper/` | The helper's Java, `build.sh`, and the built `reader.jar` the binary carries |
| `src/image.rs`, `src/deflate.rs` | The raw `screencap` frame, shrinking it, PNG, zlib and base64 (the fallback when the helper takes no JPEG) |
| `src/units.rs` | Screen units: the pixels of a full screenshot, longer edge at most 1568 |
| `src/fake.rs`, `src/tests.rs` | A fake phone that moves between screens, and the harness against it; goldens in `tests/goldens` |
| `tests/page.rs` | Page reader layout and scan limits in headless Chromium |
| `tests/binary.rs` | The built binary: conformance, and a request off a device |
| `setup.sh` | The phone's speed settings, as root: apply, `--boot`, `--revert`; `tests/setup.rs` runs it on fake commands |

Gates: `make check-harnesses` from the repository's root.
