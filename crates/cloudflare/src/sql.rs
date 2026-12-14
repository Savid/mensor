//! The object's `SQLite` database: its history, what its hand remembers, and
//! its files.
//!
//! The database's writes are synchronous, and the platform commits every
//! write made between two awaits together. So an item and the work it
//! describes are stored as one whenever nothing waits between them. That
//! commit does not undo a write when a later one fails, so the rows of one
//! append are written in a transaction of their own.

use mensor_hand::{Core, FileSystem, FsFuture};
use mensor_mind::{Item, Outcome};
use mensor_object::{Storage, StorageError, Stored, image_data, rows, window, with_image_data};
use worker::{
    Date, SqlStorage, SqlStorageValue, State,
    js_sys::{Function, Reflect},
    wasm_bindgen::{JsCast, JsValue, closure::ScopedClosure},
};

/// The tables, made when an object is first constructed. Beside an item
/// its row holds when it was stored, its type, and the key of a prompt
/// that has one. The data of the images an item carries is kept apart, in
/// `media`, as a JSON array with one string for each: a history page or an
/// event reads `items` alone. An item stored before `media` was made holds
/// its images whole, and is read as it is.
const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS items (
    at INTEGER PRIMARY KEY, time INTEGER NOT NULL, kind TEXT NOT NULL, key TEXT, item TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS media (at INTEGER PRIMARY KEY, data TEXT NOT NULL);
CREATE INDEX IF NOT EXISTS summaries ON items (at) WHERE kind = 'summary';
CREATE INDEX IF NOT EXISTS keys ON items (key) WHERE key IS NOT NULL;
CREATE TABLE IF NOT EXISTS hand (id INTEGER PRIMARY KEY CHECK (id = 0), core TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS files (path TEXT PRIMARY KEY, content BLOB NOT NULL);
";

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

/// Whether `item` shows images whose data it does not hold.
fn lacks_image_data(item: &Item) -> bool {
    matches!(
        item,
        Item::Outcome { outcome: Outcome::Shown { media, .. }, .. }
            if media.iter().any(|image| image.media.data.is_empty())
    )
}

/// One item, from the first column of a row, with the data of its images
/// from the second when the query selects one. A null there is an item with
/// no `media` row: one with no images, or one stored before `media` was
/// made, which holds its images whole.
fn item(row: Vec<SqlStorageValue>) -> Result<Item, StorageError> {
    let mut columns = row.into_iter();
    let item = text(columns.next()).map_err(StorageError)?;
    let item: Item = serde_json::from_str(&item)
        .map_err(|error| StorageError(format!("a stored item is not one: {error}")))?;
    match columns.next() {
        Some(SqlStorageValue::Null) if lacks_image_data(&item) => Err(StorageError(
            "the data of a stored item's images is missing".into(),
        )),
        None | Some(SqlStorageValue::Null) => Ok(item),
        data => with_image_data(item, &text(data).map_err(StorageError)?),
    }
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

    /// The items a query selects.
    fn items(
        &self,
        query: &str,
        bindings: Vec<SqlStorageValue>,
    ) -> Result<Vec<Item>, StorageError> {
        let rows = self.db.run(query, bindings).map_err(StorageError)?;
        rows.into_iter().map(item).collect()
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
            "SELECT item FROM items WHERE kind = 'summary' ORDER BY at DESC LIMIT 1",
            Vec::new(),
        )?;
        let from = match summary.first() {
            Some(Item::Summary { from, .. }) => *from,
            _ => 0,
        };
        let items = window(self, from)?;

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
            let data = image_data(item);
            let bare = data.as_ref().map(|_| item.without_image_data());
            let written = serde_json::to_string(bare.as_ref().unwrap_or(item))
                .map_err(|error| StorageError(format!("an item could not be written: {error}")))?;
            let key = item.key().map_or(SqlStorageValue::Null, Into::into);
            rows.push((at, item.kind(), key, written, data));
        }
        let count = i64::try_from(rows.len()).unwrap_or(i64::MAX);
        let db = &self.db;
        let mut rows = Some(rows);
        let mut write = || -> Result<(), String> {
            for (at, kind, key, written, data) in rows.take().unwrap_or_default() {
                db.run(
                    "INSERT INTO items (at, time, kind, key, item) VALUES (?, ?, ?, ?, ?)",
                    vec![at.into(), now.into(), kind.into(), key, written.into()],
                )?;
                if let Some(data) = data {
                    db.run(
                        "INSERT INTO media (at, data) VALUES (?, ?)",
                        vec![at.into(), data.into()],
                    )?;
                }
            }
            Ok(())
        };
        // An item kept without the media row it names would be read with
        // no image data: both are written, or neither.
        self.db.atomically(&mut write).map_err(StorageError)?;
        self.length += count;
        Ok(())
    }

    fn read(&self, from: u64, limit: usize) -> Result<Vec<Item>, StorageError> {
        let from = i64::try_from(from).unwrap_or(i64::MAX);
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        self.items(
            "SELECT items.item, media.data FROM items LEFT JOIN media ON media.at = items.at \
             WHERE items.at >= ? ORDER BY items.at LIMIT ?",
            vec![from.into(), limit.into()],
        )
    }

    fn listed(&self, from: u64, limit: usize) -> Result<Vec<Item>, StorageError> {
        let from = i64::try_from(from).unwrap_or(i64::MAX);
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        let mut items = self.items(
            "SELECT item FROM items WHERE at >= ? ORDER BY at LIMIT ?",
            vec![from.into(), limit.into()],
        )?;
        // Only an item stored before `media` was made still holds its data.
        items.iter_mut().for_each(Item::shed_image_data);
        Ok(items)
    }

    fn prompt(&self, key: &str) -> Result<Option<String>, StorageError> {
        let found = self.items(
            "SELECT item FROM items WHERE key = ? LIMIT 1",
            vec![key.into()],
        )?;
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
            Some(SqlStorageValue::String(text)) => Ok(text.into_bytes()),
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

    use mensor_mind::Image;
    use mensor_protocol::Media;

    use super::*;

    /// Rows by table, and the most image data a `media` row takes, as a
    /// Durable Object's `SQLite` refuses a value over 2 MB.
    #[derive(Default)]
    struct Fake {
        items: RefCell<Vec<i64>>,
        media: RefCell<Vec<i64>>,
        largest: usize,
    }

    impl Database for Fake {
        fn run(
            &self,
            query: &str,
            bindings: Vec<SqlStorageValue>,
        ) -> Result<Vec<Vec<SqlStorageValue>>, String> {
            let at = match bindings.first() {
                Some(SqlStorageValue::Integer(at)) => *at,
                _ => return Ok(Vec::new()),
            };
            if query.starts_with("INSERT INTO items") {
                self.items.borrow_mut().push(at);
            } else if query.starts_with("INSERT INTO media") {
                match bindings.get(1) {
                    Some(SqlStorageValue::String(data)) if data.len() > self.largest => {
                        return Err("string or blob too big: SQLITE_TOOBIG".into());
                    }
                    _ => self.media.borrow_mut().push(at),
                }
            }
            Ok(Vec::new())
        }

        /// As `transactionSync` does: what failed work wrote is undone.
        fn atomically(&self, work: &mut dyn FnMut() -> Result<(), String>) -> Result<(), String> {
            let before = (self.items.borrow().clone(), self.media.borrow().clone());
            let ran = work();
            if ran.is_err() {
                *self.items.borrow_mut() = before.0;
                *self.media.borrow_mut() = before.1;
            }
            ran
        }

        fn now(&self) -> i64 {
            0
        }
    }

    fn shown(data: &str) -> Item {
        Item::Outcome {
            tool_use: "tu_1".into(),
            call: Some(1),
            outcome: Outcome::Shown {
                output: serde_json::json!({"drawn": true}),
                media: vec![Image {
                    bytes: 3,
                    sha256: String::new(),
                    media: Media {
                        media_type: "image/png".into(),
                        width: 1,
                        height: 1,
                        data: data.into(),
                    },
                }],
            },
        }
    }

    #[test]
    fn an_item_whose_image_data_cannot_be_stored_is_not_stored_either() {
        let mut store = SqlStore::new(Fake {
            largest: 8,
            ..Fake::default()
        });
        let failed = store.append(&[Item::Trimmed { before: 0 }, shown(&"A".repeat(16))]);
        assert!(failed.is_err());
        assert_eq!(*store.db.items.borrow(), Vec::<i64>::new());
        assert_eq!(*store.db.media.borrow(), Vec::<i64>::new());
        // The next append takes the place the failed one did not.
        store.append(&[shown("AAAA")]).unwrap();
        assert_eq!(*store.db.items.borrow(), [0]);
        assert_eq!(*store.db.media.borrow(), [0]);
    }

    #[test]
    fn an_item_read_without_the_data_of_its_images_is_refused() {
        let bare = serde_json::to_string(&shown("AAAA").without_image_data()).unwrap();
        let read = item(vec![bare.clone().into(), SqlStorageValue::Null]);
        assert_eq!(
            read,
            Err(StorageError(
                "the data of a stored item's images is missing".into()
            ))
        );
        // Listed alone, with no column for the data, it is read as it is.
        assert!(item(vec![bare.into()]).is_ok());
        // An item stored before `media` was made holds its images whole.
        let whole = serde_json::to_string(&shown("AAAA")).unwrap();
        assert_eq!(
            item(vec![whole.into(), SqlStorageValue::Null]),
            Ok(shown("AAAA"))
        );
        let none = serde_json::to_string(&Item::Trimmed { before: 0 }).unwrap();
        assert!(item(vec![none.into(), SqlStorageValue::Null]).is_ok());
    }
}
