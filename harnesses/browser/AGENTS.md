# browser-harness

Follow harness-kit's `HARNESS.md` and `AGENTS.md`: mechanism, not policy of its own; policy comes from `--policy`; stop when a decision might change; never answer a dialog; bound every input and every wait;
no `unsafe`, no `unwrap` or `expect` outside tests; no polling but the look `wait` takes every 500 ms, for what no event tells.

| File | What |
|---|---|
| `src/lib.rs` | The commands, the policy, the harness the daemon serves |
| `src/session.rs` | One running browser: start, close, and each command as a bounded action |
| `src/page.rs` | Reading a page: what a reply shows of it, its facts, where an element is |
| `src/settle.rs` | Waiting on events for what an action started: answers, loads, moves, requests |
| `src/outcome.rs` | The outcome and facts an action answers with |
| `src/watch.rs` | The hook on the CDP reader thread: tabs, documents, dialogs, downloads |
| `src/cdp.rs` | The CDP client over the pipe: writer and reader threads, framing, answers, subscriptions |
| `src/methods.rs` | The CDP methods used, and their answers |
| `src/launch.rs` | Starting the browser through `sh` with fds 3 and 4, its environment, its process group |
| `src/snapshot.rs` | The accessibility tree as lines with refs |
| `src/secret.rs` | A secret filled in for the caller: what is known of its field, the filling, and taking it out again |
| `src/blank.rs` | Blanking it in all the browser says (`cdp.rs` does that as each message comes, so nothing after sees it or can cut it) |
| `src/lines.rs` | What of those lines a reply shows: a window, what changed, or what holds a text |
| `src/keys.rs`, `src/downloads.rs` | Keys by name, PNG size; downloads kept by name |
| `tests/browser.rs` | Against a real Chromium (`CHROMIUM_BIN`), requests checked as the daemon checks them |
| `tests/binary.rs` | Conformance, a session through the client |

Gates: `make check-harnesses` from the repository's root with `CHROMIUM_BIN` set to a Chrome or Chromium binary.
