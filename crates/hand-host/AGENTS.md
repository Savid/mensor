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
  that keeps harness-kit's `HARNESS.md`. `Launch` runs it, for `schema`,
  each request and `stop` alike: in the hand's workspace, with a cleared
  environment and an allow list of variables, and `--policy` when the hand
  has one. Every run has a deadline that covers its exit. Exit codes 0, 2
  and 3 are results, 64 a refusal and anything else a failure. The policy
  is enforced by the harness, which harness-kit makes refuse a request
  that loosens it; the hand never edits requests for it. A cancelled call
  kills the client, never the daemon, which finishes its action.
  `Harness::stop` is the session's end: whoever runs the hand awaits it
  before removing the hand's directory, and it waits for the daemon to let
  go of `sock.lock`, killing its process group if it does not. Dropping
  the last unstopped copy only asks.
- `Cloning::refusing` refuses every clone before copying, for a hand with
  a harness whose sessions are shared.
