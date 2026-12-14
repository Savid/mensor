# mensor-hand-host

A hand on a machine: the driver, the dial, and the capabilities that touch
the machine.

- A hand dials through a `Dial`, which returns a `Link`. `WebSocket` dials
  over a network, and `crates/mensor/src/local.rs` in memory.
- `clone` (`src/capabilities/clone.rs`) is never shown to the model. It
  makes every copy or none, under a `.part` name until the copy is whole.
- `Commands` runs each command in a process group of its own, and kills
  every group it started when its last copy is dropped, which is when its
  hand ends. What a command leaves running outlives its call, never its
  hand.
- `Harness` (`src/capabilities/harness.rs`) offers a harness, a program
  that keeps harness-kit's `HARNESS.md`. The split is fixed: mensor
  discovers the commands, supplies the configuration, sends requests and
  asks sessions to stop; harness-kit owns the daemon's creation, identity,
  locking, termination and cleanup; each harness owns its environment.
  Nothing here finds, signals or waits on a daemon.
  - `Launch` runs it, for `schema`, each request and `stop` alike: in the
    hand's workspace, with a cleared environment and an allow list of
    variables, and `--policy` when the hand has one. Every run has a
    deadline that covers its exit. Exit codes 0, 2 and 3 are results, 64 a
    refusal and anything else a failure.
  - The policy is enforced by the harness, which harness-kit makes refuse a
    request that loosens it; the hand never edits requests for it.
  - A cancelled call kills the client, never the daemon, which finishes
    its action.
  - A hand owns a session of its own only once it has sent a request
    through it: a hand that fails to start, cannot reach its mind, or
    connects and sits idle leaves a daemon it finds alone, since
    `--harness-dir` may point it at another's. A clone's state folder is
    made for it alone, so its harnesses own their sessions from the start
    (`Harness::claim`): letting a clone go, or undoing one, always runs
    `stop` first, even one started again that has not driven them since. Whoever runs the hand awaits
    `Harness::stop` as the hand ends, before removing its folders: `stop
    --timeout 5000`, killed past eight seconds, whose exit says whether
    harness-kit made sure the daemon is gone. Dropping the last copy of an
    owned, unstopped one only asks.
  - A failed stop removes nothing: the daemon works in the hand's folder
    and harness-kit's record of it is in the session's. A clone's copy
    and state are then kept and logged, the state marked `.stop-failed`.
    The next start of the hand lists its own clones folder's `.state`,
    takes each marked ID only if it is `<mind>~<hand>.<code>`, derives
    the state and copy from that folder and the ID, refuses any reached
    through a link, runs `stop` on them, removes them once it exits 0, and
    starts no hand on such a copy. No absolute path is ever recorded.
- A clone undone part-way is undone in order, on a task of its own that
  the call waits for, so cancelling the call cannot cut it short: each
  hand it started is stopped and awaited, its sessions with it, and only
  then are the copies removed, but for one whose sessions may not have
  ended. `Started::stop` resolves within seconds, and says which.
