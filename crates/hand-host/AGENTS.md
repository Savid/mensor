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
  - A harness built owns no session. Whoever runs the hand claims it once
    the whole hand has started, so a hand that fails to start touches no
    session, and awaits `Harness::stop` as the hand ends, before removing
    its folders: `stop --timeout 5000`, killed past eight seconds, whose
    exit says whether harness-kit made sure the daemon is gone. A failure
    is logged. Dropping the last copy of a claimed, unstopped one only
    asks.
- A clone undone part-way is undone in order: each hand it started is
  stopped and awaited, its sessions with it, and only then are the copies
  removed. `Started::stop` resolves within seconds.
