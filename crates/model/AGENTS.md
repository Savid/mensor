# mensor-model

Requests and answers for the Messages API, Chat Completions and the
Responses API.

- This crate builds each API's requests and reads its answers
  (`src/messages.rs`, `src/chat.rs`, `src/responses.rs`), retries
  included. Hosts only send.
- A request is written from structs that borrow the conversation, never
  through a `serde_json::Value`.
- Every request streams, and `Reading` turns the events back into one
  answer.
- Claude is sent only the newest assistant message's thinking, and a cache
  breakpoint on the message before it, which the next request repeats.
- Every error message goes through `mensor_mind::tidy_error`, told the
  request's images, so neither a log nor a history keeps an image a server
  echoed, whole or in part, or an endless message. `Exchange::answered` is
  the one place: every error it gives, of every path (an error status, a
  reply that says it failed, a stream that broke off), passes through it.
