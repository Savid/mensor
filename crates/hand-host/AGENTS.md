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
  that keeps harness-kit's `HARNESS.md`. It reads `PROGRAM schema` once,
  as the hand starts, and runs the client once per call. Exit codes 0, 2
  and 3 are results, 64 a refusal and anything else a failure. Policy
  fields are the hand's: they are left out of every input schema, removed
  from what the model sends, and set from the policy. A cancelled call
  kills the client, never the daemon, which finishes its action. Dropping
  the last copy runs `PROGRAM --dir DIR stop` and does not wait.
