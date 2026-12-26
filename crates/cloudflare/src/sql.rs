//! The object's `SQLite` database: its history, what its own hand remembers,
//! that hand's files, and the tokens of its mind that were revoked.
//!
//! The database's writes are synchronous, and the platform commits every
//! write made between two awaits together. So an item and the work it
//! describes are stored as one whenever nothing waits between them. That
//! commit does not undo a write when a later one fails, so the rows of one
//! append are written in a transaction of their own.

use std::collections::BTreeSet;

use mensor_api::TokenName;
use mensor_hand::{Core, FileSystem, FsFuture};
use mensor_mind::Item;
use mensor_object::{Storage, StorageError, Stored, rows};
use worker::{
    Date, SqlStorage, SqlStorageValue, State,
    js_sys::{Function, Reflect},
    wasm_bindgen::{JsCast, JsValue, closure::ScopedClosure},
};

/// The tables, made when an object is first constructed. Beside an item
/// its row holds when it was stored, its type, and the key of a prompt
/// that has one. A row holds 8 MB at the most, and a result as large as a
/// hand may send is more: an item longer than [`PART`] is cut into parts,
/// its first in its row and `parts` more of them in their own.
const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS items (
    at INTEGER PRIMARY KEY, time INTEGER NOT NULL, kind TEXT NOT NULL, key TEXT, item TEXT NOT NULL,
    parts INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS parts (
    at INTEGER NOT NULL, part INTEGER NOT NULL, item TEXT NOT NULL, PRIMARY KEY (at, part)
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS summaries ON items (at) WHERE kind = 'summary';
CREATE INDEX IF NOT EXISTS keys ON items (key) WHERE key IS NOT NULL;
CREATE TABLE IF NOT EXISTS hand (id INTEGER PRIMARY KEY CHECK (id = 0), core TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS revoked (token TEXT PRIMARY KEY) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS files (path TEXT PRIMARY KEY, content BLOB NOT NULL);
";

/// The most bytes of an item one row holds.
const PART: usize = 4 * 1024 * 1024;

/// Makes the tables.
pub(crate) fn prepare(sql: &SqlStorage) -> Result<(), String> {
    run(sql, SCHEMA, Vec::new()).map(drop)
}

/// Runs one statement to its end, and returns its rows.
fn run(
    sql: &SqlStorage,
    query: &str,
    bindings: Vec<SqlStorageValue>,
) -> Result<Vec<Vec<SqlStorageValue>>, String> {
    let cursor = sql
        .exec(query, bindings)
        .map_err(|error| error.to_string())?;
    cursor
        .raw()
        .collect::<Result<_, _>>()
        .map_err(|error| error.to_string())
}

fn text(value: Option<SqlStorageValue>) -> Result<String, String> {
    match value {
        Some(SqlStorageValue::String(text)) => Ok(text),
        other => Err(format!("a column that holds text held {other:?}")),
    }
}

/// Keeps the name of a token that is taken no longer.
pub(crate) fn revoke(sql: &SqlStorage, token: &TokenName) -> Result<(), String> {
    let query = "INSERT OR IGNORE INTO revoked (token) VALUES (?)";
    run(sql, query, vec![token.to_string().into()]).map(drop)
}

/// The names of the tokens taken no longer.
pub(crate) fn revoked(sql: &SqlStorage) -> Result<BTreeSet<TokenName>, String> {
    let rows = run(sql, "SELECT token FROM revoked", Vec::new())?;
    let names = rows.into_iter().map(|row| {
        let name = text(row.into_iter().next())?;
        name.parse().map_err(|_| format!("{name} names no token"))
    });
    names.collect()
}

/// Cuts `written` into parts of at most `most` bytes, each whole characters.
fn cut(written: &str, most: usize) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut rest = written;
    while rest.len() > most {
        let (part, after) = rest.split_at(rest.floor_char_boundary(most));
        parts.push(part);
        rest = after;
    }
    parts.push(rest);
    parts
}

/// What the history is kept in: statements, and transactions of them.
pub(crate) trait Database {
    /// Runs one statement to its end, and returns its rows.
    fn run(
        &self,
        query: &str,
        bindings: Vec<SqlStorageValue>,
    ) -> Result<Vec<Vec<SqlStorageValue>>, String>;

    /// Runs `work` as one transaction: when it fails, nothing it wrote is kept.
    fn atomically(&self, work: &mut dyn FnMut() -> Result<(), String>) -> Result<(), String>;

    /// The time, in milliseconds since the epoch, that a row is stored at.
    fn now(&self) -> i64 {
        i64::try_from(Date::now().as_millis()).unwrap_or(i64::MAX)
    }
}

/// The object's own database, with the storage that makes its transactions.
pub(crate) struct ObjectSql {
    sql: SqlStorage,
    storage: JsValue,
}

impl ObjectSql {
    pub(crate) fn new(state: &State) -> Self {
        Self {
            sql: state.storage().sql(),
            storage: state
                .as_raw()
                .storage()
                .map_or(JsValue::UNDEFINED, Into::into),
        }
    }
}

impl Database for ObjectSql {
    fn run(
        &self,
        query: &str,
        bindings: Vec<SqlStorageValue>,
    ) -> Result<Vec<Vec<SqlStorageValue>>, String> {
        run(&self.sql, query, bindings)
    }

    /// `storage.transactionSync`: SQL may not begin a transaction itself.
    fn atomically(&self, work: &mut dyn FnMut() -> Result<(), String>) -> Result<(), String> {
        let transaction = Reflect::get(&self.storage, &JsValue::from_str("transactionSync"))
            .ok()
            .and_then(|found| found.dyn_into::<Function>().ok())
            .ok_or("the object's storage has no transactionSync")?;
        let mut failed = None;
        let mut step = || -> Result<JsValue, JsValue> {
            work().map(|()| JsValue::UNDEFINED).map_err(|error| {
                let thrown = JsValue::from_str(&error);
                failed = Some(error);
                thrown
            })
        };
        let closure =
            ScopedClosure::<dyn FnMut() -> Result<JsValue, JsValue>>::borrow_mut(&mut step);
        let ran = transaction.call1(&self.storage, closure.as_js_value());
        drop(closure);
        match ran {
            Ok(_) => Ok(()),
            Err(thrown) => {
                Err(failed.unwrap_or_else(|| format!("the transaction failed: {thrown:?}")))
            }
        }
    }
}

/// The history and the hand's memory, in the `items` and `hand` tables.
pub(crate) struct SqlStore<D> {
    db: D,
    length: i64,
}

impl<D: Database> SqlStore<D> {
    pub(crate) fn new(db: D) -> Self {
        Self { db, length: 0 }
    }

    /// The items `chosen` picks, a query's end.
    fn items(
        &self,
        chosen: &str,
        bindings: Vec<SqlStorageValue>,
    ) -> Result<Vec<Item>, StorageError> {
        let query = format!("SELECT item, at, parts FROM items {chosen}");
        let rows = self.db.run(&query, bindings).map_err(StorageError)?;
        rows.into_iter().map(|row| self.item(row)).collect()
    }

    /// The item of a row, with its other parts.
    fn item(&self, row: Vec<SqlStorageValue>) -> Result<Item, StorageError> {
        let mut row = row.into_iter();
        let mut written = text(row.next()).map_err(StorageError)?;
        if let (Some(at), Some(SqlStorageValue::Integer(1..))) = (row.next(), row.next()) {
            let query = "SELECT item FROM parts WHERE at = ? ORDER BY part";
            for part in self.db.run(query, vec![at]).map_err(StorageError)? {
                written += &text(part.into_iter().next()).map_err(StorageError)?;
            }
        }
        serde_json::from_str(&written)
            .map_err(|error| StorageError(format!("a stored item is not one: {error}")))
    }
}

impl<D: Database> Storage for SqlStore<D> {
    fn load(&mut self) -> Result<Stored, StorageError> {
        let last = self
            .db
            .run("SELECT MAX(at) FROM items", Vec::new())
            .map_err(StorageError)?;
        self.length = match last.into_iter().flatten().next() {
            Some(SqlStorageValue::Integer(last)) => last + 1,
            _ => 0,
        };
        let summary = self.items(
            "WHERE kind = 'summary' ORDER BY at DESC LIMIT 1",
            Vec::new(),
        )?;
        let from = match summary.first() {
            Some(Item::Summary { from, .. }) => *from,
            _ => 0,
        };
        let items = self.read(from, usize::MAX)?;

        let hand = self
            .db
            .run("SELECT core FROM hand", Vec::new())
            .map_err(StorageError)?
            .into_iter()
            .next();
        let hand = match hand {
            Some(row) => {
                let core = text(row.into_iter().next()).map_err(StorageError)?;
                let core: Core = serde_json::from_str(&core).map_err(|error| {
                    StorageError(format!("the stored hand is not one: {error}"))
                })?;
                Some(core)
            }
            None => None,
        };
        Ok(Stored { from, items, hand })
    }

    fn append(&mut self, items: &[Item]) -> Result<(), StorageError> {
        let now = self.db.now();
        let mut rows = Vec::with_capacity(items.len());
        for (at, item) in (self.length..).zip(items) {
            let written = serde_json::to_string(item)
                .map_err(|error| StorageError(format!("an item could not be written: {error}")))?;
            let key = item.key().map_or(SqlStorageValue::Null, Into::into);
            rows.push((at, item.kind(), key, written));
        }
        let count = i64::try_from(rows.len()).unwrap_or(i64::MAX);
        let db = &self.db;
        let mut rows = Some(rows);
        let mut write = || -> Result<(), String> {
            for (at, kind, key, written) in rows.take().unwrap_or_default() {
                let parts = cut(&written, PART);
                let more = i64::try_from(parts.len() - 1).unwrap_or(i64::MAX);
                let first = parts[0].to_owned();
                db.run(
                    "INSERT INTO items (at, time, kind, key, parts, item) VALUES (?, ?, ?, ?, ?, ?)",
                    vec![
                        at.into(),
                        now.into(),
                        kind.into(),
                        key,
                        more.into(),
                        first.into(),
                    ],
                )?;
                for (part, item) in (1_i64..).zip(&parts[1..]) {
                    db.run(
                        "INSERT INTO parts (at, part, item) VALUES (?, ?, ?)",
                        vec![at.into(), part.into(), (*item).to_owned().into()],
                    )?;
                }
            }
            Ok(())
        };
        self.db.atomically(&mut write).map_err(StorageError)?;
        self.length += count;
        Ok(())
    }

    fn read(&self, from: u64, limit: usize) -> Result<Vec<Item>, StorageError> {
        let from = i64::try_from(from).unwrap_or(i64::MAX);
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        self.items(
            "WHERE at >= ? ORDER BY at LIMIT ?",
            vec![from.into(), limit.into()],
        )
    }

    fn prompt(&self, key: &str) -> Result<Option<String>, StorageError> {
        let found = self.items("WHERE key = ? LIMIT 1", vec![key.into()])?;
        Ok(match found.into_iter().next() {
            Some(Item::Prompt { text, .. }) => Some(text),
            _ => None,
        })
    }

    fn keep(&mut self, hand: &Core) -> Result<(), StorageError> {
        let written = serde_json::to_string(hand)
            .map_err(|error| StorageError(format!("the hand could not be written: {error}")))?;
        self.db
            .run(
                "INSERT INTO hand (id, core) VALUES (0, ?) \
                 ON CONFLICT (id) DO UPDATE SET core = excluded.core",
                vec![written.into()],
            )
            .map(drop)
            .map_err(StorageError)
    }
}

/// The hand's files, one row each in the `files` table.
pub(crate) struct SqlFiles {
    sql: SqlStorage,
}

impl SqlFiles {
    pub(crate) fn new(sql: SqlStorage) -> Self {
        Self { sql }
    }

    fn read_now(&self, path: &str) -> Result<Vec<u8>, String> {
        let key = rows::key(path)?;
        let row = run(
            &self.sql,
            "SELECT content FROM files WHERE path = ?",
            vec![key.into()],
        )?
        .into_iter()
        .next();
        match row.and_then(|row| row.into_iter().next()) {
            Some(SqlStorageValue::Blob(bytes)) => Ok(bytes),
            Some(other) => Err(format!("its row holds {other:?}")),
            None => Err("no such file".into()),
        }
    }

    fn write_now(&self, path: &str, content: Vec<u8>) -> Result<(), String> {
        let key = rows::key(path)?;
        if key.is_empty() {
            return Err("it is the directory files start from".into());
        }
        run(
            &self.sql,
            "INSERT INTO files (path, content) VALUES (?, ?) \
             ON CONFLICT (path) DO UPDATE SET content = excluded.content",
            vec![key.into(), content.into()],
        )
        .map(drop)
    }

    fn list_now(&self, path: &str) -> Result<Vec<String>, String> {
        let directory = rows::key(path)?;
        // Every key under a directory starts with its key and a slash, and
        // so sorts before the same key followed by the character after one.
        let rows = if directory.is_empty() {
            run(&self.sql, "SELECT path FROM files", Vec::new())?
        } else {
            run(
                &self.sql,
                "SELECT path FROM files WHERE path >= ? AND path < ?",
                vec![
                    format!("{directory}/").into(),
                    format!("{directory}0").into(),
                ],
            )?
        };
        let keys: Vec<String> = rows
            .into_iter()
            .map(|row| text(row.into_iter().next()))
            .collect::<Result<_, _>>()?;
        rows::children(&directory, keys.iter().map(String::as_str))
            .ok_or_else(|| "no such directory".into())
    }
}

impl FileSystem for SqlFiles {
    fn read(&self, path: &str) -> FsFuture<'_, Vec<u8>> {
        let read = self.read_now(path);
        Box::pin(async move { read })
    }

    fn write(&self, path: &str, content: Vec<u8>) -> FsFuture<'_, ()> {
        let wrote = self.write_now(path, content);
        Box::pin(async move { wrote })
    }

    fn list(&self, path: &str) -> FsFuture<'_, Vec<String>> {
        let listed = self.list_now(path);
        Box::pin(async move { listed })
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use super::*;

    /// The places of the items kept, and the longest an item may be, as a
    /// Durable Object's `SQLite` refuses a value over 8 MB.
    struct Fake {
        items: RefCell<Vec<i64>>,
        largest: usize,
    }

    impl Database for Fake {
        fn run(
            &self,
            _query: &str,
            bindings: Vec<SqlStorageValue>,
        ) -> Result<Vec<Vec<SqlStorageValue>>, String> {
            match (bindings.first(), bindings.last()) {
                (_, Some(SqlStorageValue::String(item))) if item.len() > self.largest => {
                    Err("string or blob too big: SQLITE_TOOBIG".into())
                }
                (Some(SqlStorageValue::Integer(at)), _) => {
                    self.items.borrow_mut().push(*at);
                    Ok(Vec::new())
                }
                _ => Ok(Vec::new()),
            }
        }

        /// As `transactionSync` does: what failed work wrote is undone.
        fn atomically(&self, work: &mut dyn FnMut() -> Result<(), String>) -> Result<(), String> {
            let before = self.items.borrow().clone();
            let ran = work();
            if ran.is_err() {
                *self.items.borrow_mut() = before;
            }
            ran
        }

        fn now(&self) -> i64 {
            0
        }
    }

    #[test]
    fn items_appended_together_are_all_stored_or_none_is() {
        let ended = |tool_use: String| Item::Outcome {
            tool_use,
            call: Some(1),
            outcome: mensor_mind::Outcome::Output(serde_json::Value::Null),
        };
        let mut store = SqlStore::new(Fake {
            items: RefCell::default(),
            largest: 200,
        });
        let failed = store.append(&[ended("tu_1".into()), ended("x".repeat(200))]);
        assert!(failed.is_err());
        assert_eq!(*store.db.items.borrow(), Vec::<i64>::new());
        // The next append takes the place the failed one did not.
        store.append(&[ended("tu_1".into())]).unwrap();
        assert_eq!(*store.db.items.borrow(), [0]);
    }
    #[test]
    fn an_item_too_long_for_a_row_is_cut_between_characters() {
        // Three bytes each, so that no part of four ends between two.
        assert_eq!(cut("日本語", 4), ["日", "本", "語"]);
        assert_eq!(cut("four", 4), ["four"]);
        assert_eq!(cut("", 4), [""]);
    }
}
