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
  hand. `Commands::end` does the same, waits, and tells what is left: the
  drop can only log that.
  - On macOS (`src/capabilities/commands/job.rs`) the hand's commands run in
    one launchd job of its own, started with the first, and the hand's end
    kills everything in that job's coalition, `setsid` or not. Should the
    hand be killed, the job's program does that. The job's first process is
    the hand's own executable, started again and stopped before its `main`,
    so that macOS asks for privacy access in its name: never make it bash or
    another of Apple's programs, which are refused without asking. Nothing
    secret goes in the job's file or arguments: the environment goes through
    a pipe. If the coalition cannot be made out, no command runs: never fall
    back to a process group.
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
    request under another; the hand never edits requests for it.
  - A cancelled call kills the client, never the daemon, which finishes
    its action.
  - A hand owns a session of its own only once it has sent a request
    through it: a hand that fails to start, cannot reach its mind, or
    connects and sits idle leaves a daemon it finds alone, since
    `--harness-dir` may point it at another's. A clone's state folder is
    made for it alone, so its harnesses own their sessions from the start
    (`Harness::claim`): letting a clone go, or undoing one, always runs
    `stop` first, even one started again that has not driven them since.
    Whoever runs the hand awaits
    `Harness::stop` as the hand ends, before removing its folders: `stop
    --timeout 5000`, killed past twelve seconds, whose exit says whether
    harness-kit made sure the daemon is gone. Dropping the last copy of an
    owned, unstopped one only asks.
  - Never delete what could not be stopped, and never forget a leftover
    until it is gone. The daemon works in the clone's copy and
    harness-kit's record of it is in the clone's state. Every session
    folder in a clone's state is checked on release, rollback and
    recovery, not only the harnesses given now. Mensor runs no program
    but one it is given, never one a session's record names. So a
    session of a harness no longer given cannot be stopped: the clone is
    kept, and the log names the harnesses to give again or the folders to
    remove by hand. The copy is kept and the state marked `.left-over`
    (made if need be) when a stop fails, when such a session is there, or
    when a removal fails. Every removal's result is checked, and the copy
    goes first, the state with its marker last. No hand is started on a
    marked copy. A copy with no state ran no harness (the state is made
    before any harness runs), so it starts again as usual.
  - The next start of the hand lists its own clones folder's `.state`,
    takes each marked ID only if it is `<mind>~<hand>.<code>`, derives
    the state and copy from that folder and the ID, refuses any reached
    through a link, runs `stop` on them, and removes them once every
    session's stop exits 0. No absolute path is ever recorded.
  - Only `NotFound` means absent. A marker, state, session folder, copy
    or folder entry that cannot be read for any other reason keeps the
    clone as it is, neither started nor removed, and is logged with its
    path and error kind. `Path::exists`, `is_dir` and `is_file`, and
    `.ok()` or `flatten()` over filesystem results, are not used for
    these decisions.
  - A copy undone that cannot be removed is renamed `.part`, so it is
    never started and the next start removes it. If that fails too, as
    under a read-only parent, `Spawn::keep` has the host mark it left
    over in its state, outside that parent. `clone.rs` knows nothing of
    the state's layout. If even that fails, it is logged at `error`: the
    one case left to the operator, who removes the copy by hand.
- A clone undone part-way is undone in order, on a task of its own that
  the call waits for, so cancelling the call cannot cut it short: each
  hand it started is stopped and awaited, its sessions with it, and only
  then are the copies removed, but for one whose sessions may not have
  ended. `Started::stop` resolves within seconds, and says which.
