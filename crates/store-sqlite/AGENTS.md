# mensor-store-sqlite

The SQLite `Store` (`crates/mind/src/store.rs`).

- Appends commit in groups, and one returns only once its commit has.
- Reads go through a second, read-only connection (`reading()`), writes
  through `lock()`. So does `minds`, which reads settings a delete removes.
- `delete` is the one thing that removes rows. It commits holding the
  reading connection too, so a read that is several statements takes
  `reading()` once, for all of them. `secure_delete` writes zeros
  over them, and the log is emptied after it commits, and as a file is
  opened (`empty_log`). A log that cannot be emptied is a warning, never an
  error: a delete that committed has succeeded, and a host starts on a full
  disk. `docs/security.md` says what can be read from the file still.
- `create` writes a mind and its first items in one transaction, and a mind
  that exists with the same record counts as made.
- A mind's row holds its record as JSON, and beside it the mind whose items
  it shares and how many, which a read walks up. A child, of a fork or made
  from another's history, shares those rows without copying them.
- A mind's settings are a row of `settings`, keyed by their digest
  (`MindSettings::digest`) and kept once for every mind made with them; the
  mind's row names the digest and its record leaves them out. `minds` reads
  each once and shares it.
- A file that holds tables other than these is refused, and so is one
  another process has open: `open` holds a lock on `<path>-lock`.
- It passes `mensor_mind::store_suite!`. Its own tests are of its file and
  rows.
