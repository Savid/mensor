# browser-harness

Follow harness-kit's `HARNESS.md` and `AGENTS.md`: mechanism, not policy of its own; policy comes from `--policy` and a
request only narrows it; stop when a decision might change; never answer a dialog; bound every input and every wait;
no `unsafe`, no `unwrap` or `expect` outside tests; no polling.

| File | What |
|---|---|
| `src/lib.rs` | The commands, the policy, the harness the daemon serves |
| `src/session.rs` | One running browser: start, close, and each command as a bounded action |
| `src/page.rs` | Reading a page: the view, its facts, where an element is |
| `src/settle.rs` | Waiting on events for what an action started: answers, loads, moves |
| `src/outcome.rs` | The outcome and facts an action answers with |
| `src/watch.rs` | The hook on the CDP reader thread: tabs, documents, dialogs, downloads, every request held and checked |
| `src/cdp.rs` | The CDP client over the pipe: writer and reader threads, framing, answers, subscriptions |
| `src/methods.rs` | The CDP methods used, and their answers |
| `src/launch.rs` | Starting the browser through `sh` with fds 3 and 4, its environment, its process group |
| `src/allow.rs` | Allow lists, private hosts, the proxy arguments |
| `src/snapshot.rs` | The accessibility tree as lines with refs |
| `src/keys.rs`, `src/downloads.rs` | Keys by name, PNG size; downloads under their cap |
| `tests/browser.rs` | Against a real Chromium (`CHROMIUM_BIN`), requests checked as the daemon checks them |
| `tests/binary.rs` | Conformance, the schema, a session through the client |

Gates: `make check-harnesses` from the repository's root with `CHROMIUM_BIN` set to a Chrome or Chromium binary.
