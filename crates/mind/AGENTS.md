# mensor-mind

The mind as a pure state machine: the history, the turn loop, the tools and
forks, and the `Store` trait (`src/store.rs`).

- `src/tools.rs` is what the model is shown and what each tool does. A tool
  use for a hand that is away waits unissued. The mind's own tools run after
  their step's hand tools, one at a time, and a fork or a spawn runs alone
  among them.
- A prompt from outside mid-turn makes way at once (`Mind::steer`): it
  gives up a request for a step, ends a `wait` in progress with what it has
  heard, and every tool use of the step that has not started does not run,
  the mind's own tools and uses waiting for a hand that is away included.
  What has started runs on: calls on hands, and a `tell` or an `end` on
  its way. A summary is never given up, and nothing started is cancelled:
  only an interrupt does that. A message from the parent or a child
  (`from`) ends a `wait`, or one that starts with it unread, and nothing
  else: it joins the next request, so a chatty child cannot starve its
  parent's model.
- A visual stall records a `stalled` note before asking for the final
  answer. Keep the tool definitions for replay of earlier calls. Discard
  every tool use in that answer before recording its text or dispatching.
  A summary or reload preserves the stop. A new prompt clears it.
  Hold background returns from the stop until the next owner prompt.
- A `failed` item records the request's `seen`: a prompt stored from there
  on, as one that waited for a summary, is still owed an answer, and the
  mind asks once more for it.
- A failure that may pass (`ModelError::transient`) is a `failed` item with
  `retryMs` while `Settings::max_retries` allows: the mind waits that long
  (`Output::Retry`, answered with `Mind::retry`), then asks as it did. The
  wait is decided here, the longer of the API's `retry-after` and a
  backoff over the failures in a row and the mind's name, never in a
  host, and the host's timer is its only clock. Which failures may pass
  is `mensor-model`'s to say: never one that may have been billed. Only the owner's prompt or an interrupt cuts
  it short, and only a reply, a summary or the owner's prompt renews the
  count: a message from kin does neither.
- Every request given up without a reply (a prompt, an interrupt, `end`)
  is an `Output::Abandon`: a host stops asking it and tells nobody what it
  writes. A host acts on that output alone: never infer it from the next
  `Output::Ask` (none may come, as when the last hand has gone), from an
  interrupt, or by asking the mind.
- A call made before a prompt from outside mid-turn (`Mind::overtaken`)
  that is known not to have started does not run: a hand that says hello
  having never read it, or a host that queued it and `withdraw`s it. A call
  a hand read runs on.
- A tool use is routed by what the mind's hands could do when its step was
  stored (`Mind::table_at`, from the `attached` items before it), never by
  what they can do now, so a reload or a hand that comes back changed routes
  it the same. A use without `hand` runs on the only hand that could do it
  then. If that hand comes back unable to do it, the use is not run: it is
  never moved to another hand.
- A use without `hand` also runs only where the tools the model was shown
  when it was asked would have sent it (`Step.seen`, `Mind::moved_since`).
  Hands that come, go or rename a tool while the model answers make it not
  run, never run on a hand the model was not told of. `fork`, `spawn` and
  `clone_hand` without `hand` are checked the same. With or without
  `hand`, a use runs only as the tool its name meant in the tools shown
  (`Mind::meant_else`), and so does the tool `background` runs: a hand it
  names says where it runs, never what.
- A call in the background (`MindTool::Background`) is an `Item::Call`
  with `background`, stored together with the outcome that ends its tool
  use, before it is sent. How it ends is an `Item::Returned`. A summary
  carries the calls running at its `from` (`background`). The wake budget
  (`Settings::max_wakes`) is the owner's: only the owner's prompt renews
  it. A store's `known` gives `call` and `returned` items too, so a status
  read from the store knows the calls running.
- Child names and fork budgets are decided here (`src/fork.rs`), never in a
  host.
- Minds talk only to their parent and children. `Output::Tell` is a prompt
  under a key made from the tool use, so a message sent again is the same
  prompt. `Output::Watch` and `Output::Retry` live in the host's memory
  only: a mind watches, or waits the whole wait, again when it loads
  (`Mind::start`).
- A mind that ends ends every child it forked or spawned (`Output::End`,
  after its `Ended`), and its `end` tool ends only a child of its own, under
  a key made from the tool use as a `tell` is. An end whose child had ended
  already, whoever ended it, has done what it was for. Fork kin alone: a
  mind made from another's history is none. What a stop between a parent's
  end and its descendants' leaves running is `orphans`, which a host ends
  before it opens.
- A mind holds only the end of its history: everything after its last
  summary, which carries what it needs from before (`from`, `hands`,
  `lastCall`, `forksLeft`, `parent`, `children`, `switched`, `background`,
  `woke`). What reaches further back
  asks the store, a page at a time.
- What a mind looks up (a call, an outcome, the last step) is in the round
  in progress. Only a prompt's key and the last call's id are looked for
  further back.
- `src/suite.rs` is what every store does, as functions over a new, empty
  store, behind the `suite` feature. `store_suite!` writes a test for each:
  a new function joins its list there.
- A mind that has ended (`Item::Ended`) does nothing more: `next` is idle,
  it asks no model, takes no prompt and refuses every hand. Whatever reads
  hands, kin or the turn checks `ended` first.
- A mind is deleted with its `descent`, every mind it forked or spawned and
  theirs. `Store::delete` leaves each its name, as an ended root of one
  item, which is what lets go of a hand that was away and keeps the name
  from being used again: never forget the name. What a mind is loaded with
  or told of from (`tail_at`, `recent`) a store reads as of one moment, so
  that one deleted meanwhile is never loaded without its `Ended`.
- A mind made from another's history starts with what `Mind::branch` gives,
  as a fork's child starts with `Parted`: an unknown outcome for each clone
  in flight and each call on a hand it left, `Released` for those hands,
  then `Branched`, which resets its kin and numbers its calls above every
  one its keeper made.
- `spawn` makes children as `fork` does, on the same budget, but each
  shares none of its parent's history (`Origin::Fork` with `inherited` 0).
  It starts with `Parted`, whose `last_call` is the clone call's id so that
  its calls are numbered as a fork's child's are, and whose `child` is its
  name, then what it would have learned from that history as it was at the
  clone call (the switch in force, unless it was given a model, and the
  `Attached` of the hand it is made on), then its prompt. The directory a
  hand says it copied itself to is told to whoever gets the copy
  (`copied_to`). The window writes its `Parted` with both names, never "you"
  or "your parent". It keeps everything else a fork gives: the clone, the
  settings, its share and its kin.
- A `fork` or `spawn` may give each child a model of `Settings::models`, and
  an effort: a `Switched` after the child's `Parted`. The models are
  checked (`offers`, which a host checks with too) before the clone call,
  against what the host offers then. Once it is called, the choice is read
  from the tool use alone, so a host that restarts offering others makes
  the child as asked. The tools say nothing of models when fewer than two
  are offered.
- Which of the mind's own tools are offered is `Settings::tools`; when each
  applies is `Table::new`. A fork leaves a mind's tools as they were, and
  its children start with the same.
- What the window writes for an item depends on that item and those before
  it, never on later ones or on who reads it: names, not "your parent", and
  a summary's hands and kin as it stored them. A child sends its parent's
  last request as the start of its own. The exceptions are items too:
  the last summary replaces what came before it, and the last trim after it
  (`Item::Trimmed`) shows older results as a note, and the last image trim
  (`Item::ImagesTrimmed`) older images, so a request still depends only on
  the items before it, and changes once per summary or trim.
- An image is checked once, when its result arrives (`Image::of`): its
  header must say the type and size it claims. Its decoded size and SHA-256
  are kept beside it, so nothing reads it again. From then on it is
  counted, and shown, from its width and height alone (`image_tokens`).
- A summary is written from text, every image a note: an image the model
  had not been shown before a summary is lost to it. This is accepted.
- An image trim past the count keeps the newest half, rounded up, not all it
  may: each trim changes the conversation where it starts, and the model's
  cache reads only up to there, so trims come once in several images. A
  trim for the byte limit alone keeps as many as fit.
- Whether a trim is due, and whether it halves the conversation, counts
  the reasoning the request carries: none when the model is sent only the
  newest step's, all of it when `Settings::all_thinking` says the model
  the mind asks now, after any switch, is sent every step's. It says so as
  the host routes models: one the host does not offer, or no longer does
  after a restart, is its own. A host says so only of models behind the
  Messages API: another API's assistant output, kept as `Content::Other`,
  would be counted twice.
- The image count limit spares results no step has seen. A request with
  images whose content the API refused (`ModelError::refused`: 400, 413,
  415 or 422), and an explicit `trim`, leave out all current images; after
  the refusal the model is asked again at once, which shows no image, so
  once at most. Any other failure (401, 403, 404, busy, unreachable, 5xx)
  keeps them. Each
  change to the window is recorded in the history.
- `Settings::max_image_bytes` bounds the image data a mind holds: past it,
  an image trim leaves the older out, shown or not. The mind lets go of the
  data of images left out by either trim or a summary (`shed_images`).
  The store keeps them whole, so `items()` differs from the store there alone.
- A step's count stands for the next request unless a summary or trim came
  since; after an image trim, the next request is counted from its
  messages.
- A step's `under` is the fingerprint of the request that brought it
  (`ModelRequest::fingerprint`, taken from the request as sent). Its
  reasoning (`Block::Other`) goes back only to a request with the same.
  Anything that changes the model, system prompt or tools changes the
  fingerprint, and leaves out earlier reasoning.
