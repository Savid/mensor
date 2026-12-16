# mensor-mind

The mind as a pure state machine: the history, the turn loop, the tools and
forks, and the `Store` trait (`src/store.rs`).

- `src/tools.rs` is what the model is shown and what each tool does. A tool
  use for a hand that is away waits unissued. The mind's own tools run after
  their step's hand tools, one at a time, and a fork runs alone among them.
- A prompt from outside mid-turn makes way at once (`Mind::steer`): it
  gives up a request for a step, ends a `wait` in progress with what it has
  heard, and every tool use of the step that has not started does not run,
  the mind's own tools and uses waiting for a hand that is away included.
  What has started runs on: calls on hands, and a `tell` on its way. A
  summary is never given up, and nothing started is cancelled: only an
  interrupt does that. A message from the parent or a child (`from`) steers
  nothing: it joins the next request, so a chatty child cannot starve its
  parent's model.
- A `failed` item records the request's `seen`: a prompt stored from there
  on, as one that waited for a summary, is still owed an answer, and the
  mind asks once more for it.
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
  when it was asked would have sent it (`Step.seen`, `Mind::shown_route`).
  Hands that come, go or rename a tool while the model answers make it not
  run, never run on a hand the model was not told of. `fork` and
  `clone_hand` without `hand` are checked the same.
- A call in the background (`MindTool::Background`) is an `Item::Call`
  with `background`, stored with the outcome that ends its tool use, before
  it is sent: a host that stops between them never holds one whose turn
  waits on it, and a mind made from a history split between them
  (`Mind::branch`) stores that outcome as unknown. It outlives its round:
  `background` finds those running from the items held and the last
  summary's `background`, which are those running at the summary's `from`,
  and nothing before a `Parted` or `Branched`. How one ends is an
  `Item::Returned`, told among the prompts in the same words every time,
  its result quoted, and the returns between two steps within
  `max_results` together, counted once quoted. It wakes a mind at rest as
  a prompt does, and joins the next request of one that is not. A return
  is `quiet`, and wakes nothing, when the mind let the call go (an
  interrupt, a release, a `cancel`, or a fork or branch that cannot follow
  it: those store it as unknown) or when `Settings::max_wakes` returns have
  woken it since the owner last wrote (`Quiet::Held`). Only a return that
  woke the mind from rest counts (`woke`): one that joined a turn, or that
  a pause or a failure holds for a prompt, does not. The count is the
  owner's: a summary carries it (`woke`), a fork's child and a mind made
  from another's history start from none, and a message from the parent
  or a child renews nothing, since a model's word must not buy more of a
  model's time. A hello settles it as any call, and cancels any call the
  hand runs that the mind no longer waits on. Its hand runs nothing else
  until it returns. A mind's status read from the store finds those made
  before its last step among what a store `known` gives (`RUNNING`).
- Child names and fork budgets are decided here (`src/fork.rs`), never in a
  host.
- Minds talk only to their parent and children. `Output::Tell` is a prompt
  under a key made from the tool use, so a message sent again is the same
  prompt. `Output::Watch` lives in the host's memory only: a mind watches
  again when it loads (`Mind::start`).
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
- A mind made from another's history starts with what `Mind::branch` gives,
  as a fork's child starts with `Parted`: an unknown outcome for each clone
  in flight and each call on a hand it left, `Released` for those hands,
  then `Branched`, which resets its kin and numbers its calls above every
  one its keeper made.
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
