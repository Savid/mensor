# mensor-cloudflare

The Cloudflare worker: a mind and its hand `local` as one Durable Object,
over `crates/object`, its only host, and the hands that dial in. See
`docs/cloudflare.md`.

- Put what does not need the platform in `crates/object` or `src/api.rs`,
  where native tests reach it.
- An object is out of memory whenever it has nothing to do, with its hands
  still connected. So what a connection must keep is its attachment (`Link` in
  `src/mind.rs`), never a field, and the hands are named to `Object::open` from
  those. A mind loaded so takes each call it sent as sent: whatever drops a
  message, or the object from memory after a failure (`forget`), closes the
  connections, and each hand says hello again.
- The one alarm is for the mind's work, its wait for a model and the first
  token to expire: set it through `arm`, or `arm_for`, which never puts off one
  that is set.
- A name joins the index (`src/index.rs`) before its mind starts
  (`Mind::indexed`), and leaves once the mind has ended. The index says which
  objects to ask, never what a mind is doing: a list asks each. Ask it last, once
  nothing else can refuse the request, as a name stays until its mind ends. That
  lets other requests in: look again after it at whether the mind has started.
- A workerd test (`tests/workerd.rs`) starts the worker with `--var` values
  made for it, in an environment cleared down to `PATH`, `HOME` and
  `VOLTA_HOME`, with `CI` and `WRANGLER_SEND_METRICS` set, beside a scripted
  model. Some kill the runtime, to test what an object does on
  waking.
