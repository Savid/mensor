# mensor-mind-host

The server: a task per mind, the attach endpoint, the API and the model
client.

- A mind's outputs are performed in order: `Output::Append` is stored and
  `Output::Fork` made before the outputs after them.
- `Store` calls never run on a runtime thread: they go through `blocking`
  (`src/task.rs`) or `spawn_blocking`.
- `Output::Tell` is delivered, and `Output::End` performed, on a task of
  its own: a mind's task never awaits another mind's. `Output::Retry` is
  a timer the mind's task holds, and the task stays awake while the mind
  is `Retrying`. `Host::open` ends every live mind with a fork ancestor
  that has ended (`mensor_mind::orphans`) before it returns, so none of
  them runs, retries or takes a hand, then wakes every mind with work that
  needs no hand, a retrying one included. A resting mind's status comes
  from `Store::recent`, which includes the items that name its hands and
  kin.
- A hand reaches a host through `Host::connect`, which returns a
  `Connection`.
- What a mind tells its followers goes down one ordered channel each, so a
  reply's text always comes before the step that holds it. Each `writing`
  event carries its request's `seen` and a flag, `wanted` (`src/task.rs`),
  cleared on `Output::Abandon` and when the reply comes, always before
  whatever ends the request is stored. `events` (`src/http.rs`) sends no
  text whose flag is cleared once it has sent an item from `seen` on. That
  check is what keeps given-up text from following the items that ended
  its request, for a follower that keeps up and one that fell behind: text
  that races the flag is told before those items or skipped. The flag
  alone would drop the last of a reply's text, told just before it came.
- A mind is in memory only while it is awake. The way to reach its task is
  cloned only under the lock on the host's map of minds, and dropped once
  used, except by a hand's `Connection`, which holds it until the hand
  detaches. A task that rests relies on being the only holder.
- `guard` (`src/http.rs`) decides what a request reaches, with
  `mensor_api::Access`. A route that names a mind takes the name through
  `Reached`, never a bare `Path`, and attach checks the hello's mind before
  `Host::connect`. What a request opened and leaves open, as attach and
  `events` do, ends when its token expires or is revoked: it
  selects on `over`, as `guard` does for each request it lets in. A revoked
  token is refused before the store has kept it, and `Host::revoke` returns
  only once each mind has done what was queued for it before.
- `Host::stop` ends the host as an exiting process would: each mind's task
  between commands, each hand's WebSocket with 1001. A task that lives as
  long as a mind or a connection selects on `stopped` (`src/task.rs`), so
  that what it holds, the store among it, is let go.
- A mind wakes with its record's settings over the host's (`settings` in
  `src/task.rs`), and a fork's child is made with its parent's.
- A mind asks the `Model` its own model names in `Config::models`, or the
  host's own (`Inner::asking`), so models behind several APIs share one
  host. The mind puts the host's own in the request too, at the host's
  effort, for a model no longer offered (`Mind::asks`): a request's model
  goes to the API as it is.
- `Host::make` refuses a model the host does not offer (its `Model`'s own,
  or one of `Config::models`) and an effort that model's `Model` does not
  take (`mensor_mind::offers`, over the `Settings::models` that `Host::open`
  fills in, which a mind checks its children's with), checked on the
  settings a mind made from another ends up with. It decides a mind made
  from another's history with `Mind::branch`, over the store's `tail_at` and
  the other's last call, under the lock on the host's minds, so that nothing
  else makes or joins it meanwhile.
- `Host::delete` ends what is left of the mind's descent, then deletes it
  under the lock on the host's minds, so that nothing is made from one
  meanwhile. It runs on a task of its own, which a caller that hangs up
  does not stop. A child deleted before its parent stored the fork counts as
  made (`Slot::is_deleted`).
- A JSON body is read through `Body`, which refuses what it cannot read as
  a 400 problem, never axum's own rejection.
