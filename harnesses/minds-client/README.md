# minds-client

How a harness asks a mensor host's minds, shared by [mind-harness](../mind), which asks the minds of a host it is
pointed at, and [mensor-harness](../mensor), which asks those of the host it runs. It gives both the same commands and
the same replies: `minds`, `mind_ask`, `mind_wait`, `mind_read` and `mind_interrupt`, as mind-harness's README says.

- **Keyed prompts.** Each prompt goes under a key of its own, so the one request sent again after a lost answer is
  stored once, and two callers' prompts are never taken for one.
- **A turn's end.** A wait follows the mind's history as it is stored, and ends where the mind itself says its turn
  rests, pauses, fails, waits for a hand or ends.
- **The event stream.** A history is read from `/events` a bounded event at a time, on a thread of its own, and read
  again from where it stopped when the host stops sending it.

The API is reached through `curl`: TLS without a crate, and no async runtime. Dependencies are harness-kit, serde and
serde_json.
