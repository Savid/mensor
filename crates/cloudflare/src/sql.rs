//! The object's `SQLite` database: its history, the settings its mind was made
//! with, what its own hand remembers, that hand's files, and the tokens of its
//! mind that were revoked.
//!
//! The database's writes are synchronous, and the platform commits every
//! write made between two awaits together. So an item and the work it
//! describes are stored as one whenever nothing waits between them. That
//! commit does not undo a write when a later one fails, so the rows of one
//! append are written in a transaction of their own.

use std::collections::BTreeSet;

use mensor_api::TokenName;
use mensor_hand::{Core, FileSystem, FsFuture};
use mensor_mind::{Item, MindSettings};
use mensor_object::{Storage, StorageError, Stored, rows, tail};
use serde::Serialize;
use serde::de::DeserializeOwned;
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
CREATE TABLE IF NOT EXISTS made (id INTEGER PRIMARY KEY CHECK (id = 0), settings TEXT NOT NULL);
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

/// When the mind's model last failed, in milliseconds since 1970.
pub(crate) fn failed_at(sql: &SqlStorage) -> Result<i64, String> {
    let query = "SELECT time FROM items WHERE kind = 'failed' ORDER BY at DESC LIMIT 1";
    let row = run(sql, query, Vec::new())?.into_iter().flatten().next();
    match row {
        Some(SqlStorageValue::Integer(time)) => Ok(time),
        _ => Ok(0),
    }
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
        rows.into_iter().map(|row| self.whole(row)).collect()
    }

    /// The item of a row, with its other parts.
    fn whole(&self, row: Vec<SqlStorageValue>) -> Result<Item, StorageError> {
        let mut row = row.into_iter();
        let mut written = text(row.next()).map_err(StorageError)?;
        if let (Some(at), Some(SqlStorageValue::Integer(1..))) = (row.next(), row.next()) {
            let query = "SELECT item FROM parts WHERE at = ? ORDER BY part";
            for part in self.db.run(query, vec![at]).map_err(StorageError)? {
                written += &text(part.into_iter().next()).map_err(StorageError)?;
            }
        }
        parsed(&written, "item")
    }

    /// The JSON the one row of `query` holds, if it has a row.
    fn kept<T: DeserializeOwned>(&self, query: &str) -> Result<Option<T>, StorageError> {
        let rows = self.db.run(query, Vec::new()).map_err(StorageError)?;
        let Some(row) = rows.into_iter().next() else {
            return Ok(None);
        };
        let written = text(row.into_iter().next()).map_err(StorageError)?;
        parsed(&written, "row").map(Some)
    }
}

/// What `written` holds as JSON, which is a stored `what`.
fn parsed<T: DeserializeOwned>(written: &str, what: &str) -> Result<T, StorageError> {
    serde_json::from_str(written)
        .map_err(|error| StorageError(format!("a stored {what} is not one: {error}")))
}

/// `kept` as JSON.
fn written<T: Serialize>(kept: &T) -> Result<String, StorageError> {
    serde_json::to_string(kept)
        .map_err(|error| StorageError(format!("what was to be stored is not JSON: {error}")))
}

/// The tables that hold what a mind was told or did, each with the column that
/// does.
const TEXTS: [(&str, &str); 5] = [
    ("items", "item"),
    ("parts", "item"),
    ("files", "content"),
    ("made", "settings"),
    ("hand", "core"),
];

/// Replaces what the hand remembers.
const KEEP: &str = "INSERT INTO hand (id, core) VALUES (0, ?) \
                    ON CONFLICT (id) DO UPDATE SET core = excluded.core";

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
        let items = tail(self, from)?;
        Ok(Stored {
            from,
            items,
            hand: self.kept("SELECT core FROM hand")?,
            made: self.kept("SELECT settings FROM made")?.unwrap_or_default(),
        })
    }

    fn start(&mut self, hand: &Core, made: &MindSettings) -> Result<(), StorageError> {
        let (hand, made) = (written(hand)?, written(made)?);
        let mut write = || -> Result<(), String> {
            self.db.run(KEEP, vec![hand.clone().into()])?;
            let query = "INSERT INTO made (id, settings) VALUES (0, ?)";
            self.db.run(query, vec![made.clone().into()]).map(drop)
        };
        self.db.atomically(&mut write).map_err(StorageError)
    }

    fn clear(&mut self, hand: &Core) -> Result<(), StorageError> {
        let (hand, ended) = (written(hand)?, written(&Item::Ended)?);
        let now = self.db.now();
        let mut write = || -> Result<(), String> {
            for (table, text) in TEXTS {
                // Nothing may be stored here again that would write over it.
                // Copies of rows SQLite moved stay, up to a page of each: the
                // platform refuses `secure_delete` and `VACUUM`.
                let zeros = format!("UPDATE {table} SET {text} = zeroblob(octet_length({text}))");
                self.db.run(&zeros, Vec::new())?;
                self.db.run(&format!("DELETE FROM {table}"), Vec::new())?;
            }
            let query = "INSERT INTO items (at, time, kind, parts, item) VALUES (0, ?, ?, 0, ?)";
            let item = vec![now.into(), Item::Ended.kind().into(), ended.clone().into()];
            self.db.run(query, item)?;
            self.db.run(KEEP, vec![hand.clone().into()]).map(drop)
        };
        self.db.atomically(&mut write).map_err(StorageError)?;
        self.length = 1;
        Ok(())
    }

    fn append(&mut self, items: &[Item]) -> Result<(), StorageError> {
        let now = self.db.now();
        let mut rows = Vec::with_capacity(items.len());
        for (at, item) in (self.length..).zip(items) {
            let written = written(item)?;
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
        let length = u64::try_from(self.length).unwrap_or(0);
        // One at a time, so that one item's images at the most are in memory.
        let read = (from..length).take(limit).map(|at| {
            let mut item = self.item(at)?;
            item.iter_mut().for_each(Item::shed_image_data);
            Ok(item)
        });
        read.filter_map(Result::transpose).collect()
    }

    fn item(&self, at: u64) -> Result<Option<Item>, StorageError> {
        let at = i64::try_from(at).unwrap_or(i64::MAX);
        Ok(self.items("WHERE at = ?", vec![at.into()])?.pop())
    }

    fn prompt(&self, key: &str) -> Result<Option<String>, StorageError> {
        let found = self.items("WHERE key = ? LIMIT 1", vec![key.into()])?;
        Ok(match found.into_iter().next() {
            Some(Item::Prompt { text, .. }) => Some(text),
            _ => None,
        })
    }

    fn keep(&mut self, hand: &Core) -> Result<(), StorageError> {
        let kept = self.db.run(KEEP, vec![written(hand)?.into()]);
        kept.map(drop).map_err(StorageError)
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
    use std::collections::BTreeMap;

    use super::*;

    /// The items kept, by their places, and the longest an item may be, as a
    /// Durable Object's `SQLite` refuses a value over 8 MB.
    struct Fake {
        items: RefCell<BTreeMap<i64, String>>,
        largest: usize,
    }

    impl Database for Fake {
        fn run(
            &self,
            query: &str,
            bindings: Vec<SqlStorageValue>,
        ) -> Result<Vec<Vec<SqlStorageValue>>, String> {
            let mut items = self.items.borrow_mut();
            match (bindings.first(), bindings.last()) {
                (_, Some(SqlStorageValue::String(item))) if item.len() > self.largest => {
                    Err("string or blob too big: SQLITE_TOOBIG".into())
                }
                (Some(SqlStorageValue::Integer(at)), Some(SqlStorageValue::String(item))) => {
                    items.insert(*at, item.clone());
                    Ok(Vec::new())
                }
                (Some(SqlStorageValue::Integer(at)), _) => {
                    let found = items.get(at).cloned().into_iter();
                    Ok(found
                        .map(|item| vec![item.into(), (*at).into(), 0_i64.into()])
                        .collect())
                }
                _ if query.starts_with("SELECT MAX(at)") => {
                    let last = items.last_key_value();
                    Ok(vec![last.map(|(at, _)| (*at).into()).into_iter().collect()])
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
        assert!(store.db.items.borrow().is_empty());
        // The next append takes the place the failed one did not.
        store.append(&[ended("tu_1".into())]).unwrap();
        assert!(store.db.items.borrow().keys().eq(&[0]));
    }

    #[test]
    fn a_history_is_loaded_with_the_images_its_window_shows_alone() {
        let shown = |call: u64| Item::Outcome {
            tool_use: format!("tu_{call}"),
            call: Some(call),
            outcome: mensor_mind::Outcome::Shown {
                output: "seen".into(),
                media: vec![mensor_mind::Image {
                    bytes: 3,
                    sha256: "of it".into(),
                    media: mensor_protocol::Media {
                        media_type: "image/png".into(),
                        width: 1,
                        height: 1,
                        data: "QUFB".into(),
                    },
                }],
            },
        };
        let trimmed = Item::ImagesTrimmed { before: 1 };
        let mut store = SqlStore::new(Fake {
            items: RefCell::default(),
            largest: 1000,
        });
        store
            .append(&[shown(1), shown(2), trimmed.clone()])
            .unwrap();
        let loaded = [shown(1).without_image_data(), shown(2), trimmed];
        assert_eq!(store.load().unwrap().items, loaded);
    }
    #[test]
    fn an_item_too_long_for_a_row_is_cut_between_characters() {
        // Three bytes each, so that no part of four ends between two.
        assert_eq!(cut("日本語", 4), ["日", "本", "語"]);
        assert_eq!(cut("four", 4), ["four"]);
        assert_eq!(cut("", 4), [""]);
    }
}
