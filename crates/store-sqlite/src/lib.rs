//! A mind's histories in one `SQLite` file.
//!
//! Each item is one row, keyed by its mind and its index in that mind's
//! history. A fork stores only its own items: the ones it shares stay rows of
//! its parent, and a read walks up the lineage for them. An append commits
//! with `synchronous = FULL`, so it is on disk when it returns.
//!
//! A commit waits for the disk, and one commit runs at a time. So appends
//! that arrive while one is being committed wait together and share the
//! next: the minds of a busy host pay for one wait on the disk between
//! them, not one each.
//!
//! A mind that is deleted leaves its name. Its rows are written over with
//! zeros (`secure_delete`), and the log that holds them is emptied. Copies
//! of a row `SQLite` left as it moved it may stay in a page other minds'
//! rows share, until a `VACUUM`. Later rows reuse the pages freed: the file
//! itself does not shrink.
//!
//! A file is opened twice: once to write, and once more only to read. A
//! read then sees everything committed, and waits for no commit.
//!
//! Beside the item itself a row holds when it was stored, its type, and the
//! key of a prompt that has one. Those are what a reader of the file asks
//! by, and how the store finds a history's last summary and a prompt's key
//! without reading the history. A mind's row holds its record as JSON,
//! beside it the mind whose items it shares and how many, which a read
//! walks up by, and the digest of its settings: those are a row of their
//! own, kept once however many minds share them.

use std::collections::{HashMap, HashSet};
use std::fs::{File, TryLockError};
use std::path::Path;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use mensor_mind::{Item, Latest, MindRecord, MindSettings, Store, StoreError, images_shown_from};
use mensor_protocol::Name;
use rusqlite::{Connection, OptionalExtension, params};

/// What the connection that writes is set to.
const SETTINGS: &str = "
    PRAGMA journal_mode = WAL;
    PRAGMA synchronous = FULL;
    PRAGMA foreign_keys = ON;
    PRAGMA busy_timeout = 5000;
    PRAGMA secure_delete = ON;
";

const SCHEMA: &str = "
    BEGIN;
    CREATE TABLE minds (
        made      INTEGER PRIMARY KEY AUTOINCREMENT,
        name      TEXT NOT NULL UNIQUE,
        parent    TEXT REFERENCES minds (name), -- whose items it shares
        inherited INTEGER NOT NULL,             -- and how many
        record    TEXT NOT NULL,                -- the mind's record, as JSON, without
        settings  TEXT NOT NULL REFERENCES settings (digest) -- its settings
    ) STRICT;
    CREATE TABLE settings (
        digest   TEXT PRIMARY KEY, -- MindSettings::digest
        settings TEXT NOT NULL     -- as JSON
    ) STRICT;
    CREATE TABLE items (
        mind TEXT NOT NULL REFERENCES minds (name),
        at   INTEGER NOT NULL,
        time INTEGER NOT NULL, -- when it was stored, in ms since 1970
        kind TEXT NOT NULL,    -- prompt, step, call, outcome and so on
        key  TEXT,             -- of a prompt that has one
        item TEXT NOT NULL,
        PRIMARY KEY (mind, at)
    ) STRICT, WITHOUT ROWID;
    CREATE INDEX summaries ON items (mind, at) WHERE kind = 'summary';
    CREATE INDEX knowing ON items (mind, at)
        WHERE kind IN ('summary', 'attached', 'cloned', 'released', 'forked', 'parted',
                       'branched', 'ended', 'call', 'returned');
    CREATE INDEX keys ON items (mind, key) WHERE key IS NOT NULL;
    COMMIT;
";

/// The items of one mind's rows, `?2` to `?3`, that say what it knows of
/// its hands, its kin and itself, and which calls run in the background.
const KNOWN: &str = "SELECT at, item FROM items WHERE mind = ?1 AND at >= ?2 AND at < ?3 \
     AND kind IN ('summary', 'attached', 'cloned', 'released', 'forked', 'parted', \
     'branched', 'ended', 'call', 'returned') ORDER BY at";

/// A [`Store`] in one `SQLite` database.
#[derive(Debug)]
pub struct SqliteStore {
    /// The connection that writes.
    connection: Mutex<Connection>,
    /// A second connection to a file, which only reads. A database in
    /// memory has the one connection, and reads through that.
    reader: Option<Mutex<Connection>>,
    /// The appends that wait for a commit, and how those before them ended.
    appends: Mutex<Appends>,
    /// Signalled when a commit has ended.
    committed: Condvar,
    /// The file beside the database, locked until this is dropped.
    held: Option<File>,
}

impl Drop for SqliteStore {
    /// Unlocks, not only closes: a command being started has a copy of it.
    fn drop(&mut self) {
        if let Some(held) = &self.held {
            let _ = held.unlock();
        }
    }
}

/// The appends of every thread, between their arrival and their return.
#[derive(Debug, Default)]
struct Appends {
    /// How many appends have arrived: the ticket of the last.
    arrived: u64,
    /// Those no commit has taken yet, oldest first.
    waiting: Vec<Waiting>,
    /// Whether a thread is committing now.
    committing: bool,
    /// How each append a commit took has ended, until its thread reads it.
    ended: Vec<(u64, Result<(), StoreError>)>,
}

/// One append that waits for a commit: its ticket, its mind and its rows.
#[derive(Debug)]
struct Waiting {
    ticket: u64,
    name: Name,
    rows: Vec<Row>,
}

/// One item as its row holds it.
#[derive(Debug)]
struct Row {
    kind: &'static str,
    key: Option<String>,
    item: String,
}

impl SqliteStore {
    /// Opens the database at `path`, making it if it is not there.
    ///
    /// # Errors
    ///
    /// When it cannot be, or another process has it open: a host keeps its
    /// minds in memory, so two over one file would each number the same
    /// calls. The lock is on a file of its own, `<path>-lock`, so whatever
    /// only reads the database still can.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, StoreError> {
        let path = path.as_ref();
        // One file has one lock, whatever link leads to it.
        let file = path.canonicalize().unwrap_or_else(|_| path.to_owned());
        let mut beside = file.into_os_string();
        beside.push("-lock");
        let lock = File::create(&beside)
            .map_err(|error| backend(format!("{}: {error}", beside.display())))?;
        lock.try_lock().map_err(|error| match error {
            TryLockError::WouldBlock => StoreError::Backend(format!(
                "another mensor host holds {}: one host keeps its histories in a file at a time",
                path.display()
            )),
            TryLockError::Error(error) => backend(error),
        })?;
        let mut store = Self::prepare(Connection::open(path).map_err(backend)?, Some(lock))?;
        // A host stopped just after a delete committed left the text there.
        empty_log(&store.lock(), "text deleted earlier may still be in it");
        let reader = Connection::open(path).map_err(backend)?;
        reader
            .execute_batch("PRAGMA query_only = ON;")
            .map_err(backend)?;
        store.reader = Some(Mutex::new(reader));
        Ok(store)
    }

    /// A database in memory, which nothing outlives.
    pub fn in_memory() -> Result<Self, StoreError> {
        Self::prepare(Connection::open_in_memory().map_err(backend)?, None)
    }

    /// Makes the tables in a new file. A file that holds other tables, or
    /// another mensor's, is refused: its rows are not these.
    fn prepare(connection: Connection, held: Option<File>) -> Result<Self, StoreError> {
        connection.execute_batch(SETTINGS).map_err(backend)?;
        let count = |sql: &str| -> Result<i64, StoreError> {
            connection
                .query_row(sql, [], |row| row.get(0))
                .map_err(backend)
        };
        // SQLite's own tables, such as `sqlite_sequence`, aside.
        let tables = count(
            "SELECT COUNT(*) FROM sqlite_schema WHERE type = 'table' AND name NOT LIKE 'sqlite_%'",
        )?;
        let ours = count(
            "SELECT COUNT(*) FROM sqlite_schema WHERE type = 'table' \
             AND name IN ('minds', 'settings', 'items')",
        )?;
        if tables == 0 {
            connection.execute_batch(SCHEMA).map_err(backend)?;
        } else if (tables, ours) != (3, 3) {
            return Err(StoreError::Backend(
                "the file holds tables this store does not: start from a new file".into(),
            ));
        }
        Ok(Self {
            connection: Mutex::new(connection),
            reader: None,
            appends: Mutex::default(),
            committed: Condvar::new(),
            held,
        })
    }

    /// The connection that writes.
    fn lock(&self) -> MutexGuard<'_, Connection> {
        self.connection
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// The connection to read through. A delete commits only while it holds
    /// this too, so what is read under one lock is never of a mind half gone.
    fn reading(&self) -> MutexGuard<'_, Connection> {
        match &self.reader {
            Some(reader) => reader.lock().unwrap_or_else(PoisonError::into_inner),
            None => self.lock(),
        }
    }

    /// Commits a batch of appends as one, and says how each ended. An
    /// append to a mind the store does not hold is refused by itself. If
    /// the database fails, nothing of the batch is stored, and every
    /// append in it is told so.
    fn commit(&self, batch: &[Waiting]) -> Vec<(u64, Result<(), StoreError>)> {
        let mut ended = Vec::with_capacity(batch.len());
        match self.insert(batch, &mut ended) {
            Ok(()) => ended,
            Err(error) => {
                let failed = error.to_string();
                let told =
                    |waiting: &Waiting| (waiting.ticket, Err(StoreError::Backend(failed.clone())));
                batch.iter().map(told).collect()
            }
        }
    }

    fn insert(
        &self,
        batch: &[Waiting],
        ended: &mut Vec<(u64, Result<(), StoreError>)>,
    ) -> Result<(), StoreError> {
        let now = now()?;
        let mut connection = self.lock();
        let transaction = connection.transaction().map_err(backend)?;
        for waiting in batch {
            let length = match length(&transaction, &waiting.name) {
                Ok(length) => length,
                Err(missing @ StoreError::Missing(_)) => {
                    ended.push((waiting.ticket, Err(missing)));
                    continue;
                }
                Err(failed) => return Err(failed),
            };
            insert_items(&transaction, &waiting.name, length, &waiting.rows, now)?;
            ended.push((waiting.ticket, Ok(())));
        }
        transaction.commit().map_err(backend)
    }
}

/// Writes `SQLite`'s log into the file and empties it. What is committed
/// stands though it cannot be, so that is a warning of what is `left` there.
fn empty_log(connection: &Connection, left: &str) {
    let blocked = connection.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| row.get(0));
    let why = match blocked {
        Ok(false) => return,
        Ok(true) => "something else is reading the file".to_owned(),
        Err(error) => error.to_string(),
    };
    tracing::warn!(%why, "the store's log could not be emptied: {left}");
}

/// Stores `rows` as the items of `mind` from index `from`, at the time `now`.
fn insert_items(
    connection: &Connection,
    mind: &Name,
    from: u64,
    rows: &[Row],
    now: i64,
) -> Result<(), StoreError> {
    let mut insert = connection
        .prepare_cached(
            "INSERT INTO items (mind, at, time, kind, key, item) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        )
        .map_err(backend)?;
    for (at, row) in (from..).zip(rows) {
        let written = params![mind.as_str(), signed(at)?, now, row.kind, row.key, row.item];
        insert.execute(written).map_err(backend)?;
    }
    Ok(())
}

/// Stores the settings of `mind`, unless they are there, and gives what its
/// row holds: its record without them, and their digest.
fn insert_settings(
    connection: &Connection,
    mind: &MindRecord,
) -> Result<(String, String), StoreError> {
    let digest = mind.settings.digest();
    let settings = serde_json::to_string(&mind.settings).map_err(backend)?;
    connection
        .execute(
            "INSERT OR IGNORE INTO settings (digest, settings) VALUES (?1, ?2)",
            params![digest, settings],
        )
        .map_err(backend)?;
    let bare = MindRecord {
        settings: Arc::default(),
        ..mind.clone()
    };
    let record = serde_json::to_string(&bare).map_err(backend)?;
    Ok((record, digest))
}

/// The rows `items` are stored as.
fn rows(items: &[Item]) -> Result<Vec<Row>, StoreError> {
    items
        .iter()
        .map(|item| {
            Ok(Row {
                kind: item.kind(),
                key: item.key().map(str::to_owned),
                item: serde_json::to_string(item).map_err(backend)?,
            })
        })
        .collect()
}

/// Now, in ms since 1970, as a row's time.
fn now() -> Result<i64, StoreError> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(backend)?;
    i64::try_from(now.as_millis()).map_err(backend)
}

/// The mind whose items a mind's history starts with, and how many of
/// them: none for a root.
fn shares(connection: &Connection, name: &Name) -> Result<Option<(Name, u64)>, StoreError> {
    let row: Option<(Option<String>, i64)> = connection
        .query_row(
            "SELECT parent, inherited FROM minds WHERE name = ?1",
            params![name.as_str()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(backend)?;
    match row {
        None => Err(StoreError::Missing(name.clone())),
        Some((None, _)) => Ok(None),
        Some((Some(parent), inherited)) => Ok(Some((stored_name(parent)?, unsigned(inherited)?))),
    }
}

/// One of `minds`, and a mind not among them that shares its items.
fn sharing(connection: &Connection, minds: &[Name]) -> Result<Option<(Name, Name)>, StoreError> {
    let minds: HashSet<&str> = minds.iter().map(Name::as_str).collect();
    let mut select = connection
        .prepare("SELECT parent, name FROM minds WHERE parent IS NOT NULL ORDER BY made")
        .map_err(backend)?;
    let mut rows = select.query([]).map_err(backend)?;
    while let Some(row) = rows.next().map_err(backend)? {
        let (mind, by): (String, String) =
            (row.get(0).map_err(backend)?, row.get(1).map_err(backend)?);
        if minds.contains(mind.as_str()) && !minds.contains(by.as_str()) {
            return Ok(Some((stored_name(mind)?, stored_name(by)?)));
        }
    }
    Ok(None)
}

/// A mind's record, if the store holds the mind.
fn record(connection: &Connection, name: &Name) -> Result<Option<MindRecord>, StoreError> {
    let stored: Option<(String, String)> = connection
        .query_row(
            "SELECT minds.record, settings.settings FROM minds \
             JOIN settings ON settings.digest = minds.settings WHERE minds.name = ?1",
            params![name.as_str()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(backend)?;
    stored
        .map(|(record, settings)| {
            let settings = serde_json::from_str(&settings).map_err(backend)?;
            with_settings(&record, Arc::new(settings))
        })
        .transpose()
}

/// A record as stored, with the settings it was stored apart from.
fn with_settings(record: &str, settings: Arc<MindSettings>) -> Result<MindRecord, StoreError> {
    let record: MindRecord = serde_json::from_str(record).map_err(backend)?;
    Ok(MindRecord { settings, ..record })
}

/// How many items a mind's history holds, shared ones included.
fn length(connection: &Connection, name: &Name) -> Result<u64, StoreError> {
    let inherited = shares(connection, name)?.map_or(0, |(_, inherited)| inherited);
    let last: Option<i64> = connection
        .query_row(
            "SELECT MAX(at) FROM items WHERE mind = ?1",
            params![name.as_str()],
            |row| row.get(0),
        )
        .map_err(backend)?;
    match last {
        Some(last) => Ok(unsigned(last)? + 1),
        None => Ok(inherited),
    }
}

/// The lineage of a mind, youngest first: each mind in it with the indices
/// of the history that are its own rows, from the items it inherited up to
/// the items its fork inherited from it. One lookup a generation.
fn lineage(connection: &Connection, name: &Name) -> Result<Vec<(Name, u64, u64)>, StoreError> {
    let mut segments = Vec::new();
    let (mut mind, mut end) = (name.clone(), u64::MAX);
    loop {
        match shares(connection, &mind)? {
            None => {
                segments.push((mind, 0, end));
                return Ok(segments);
            }
            Some((parent, inherited)) => {
                segments.push((mind, inherited.min(end), end));
                end = end.min(inherited);
                mind = parent;
            }
        }
    }
}

/// A lineage cut at index `before`: only the indices below it.
fn before(lineage: Vec<(Name, u64, u64)>, before: u64) -> Vec<(Name, u64, u64)> {
    lineage
        .into_iter()
        .map(|(mind, start, end)| (mind, start, end.min(before)))
        .filter(|(_, start, end)| start < end)
        .collect()
}

/// The last item in a lineage that `filter` holds for. `source` is `items`,
/// with the index to search by if the planner must be told, `filter` is
/// SQL over it, and `value` is its `?4` if it has one.
fn last(
    connection: &Connection,
    lineage: &[(Name, u64, u64)],
    (source, filter): (&str, &str),
    value: Option<&str>,
) -> Result<Option<Item>, StoreError> {
    let query = format!(
        "SELECT item FROM {source} WHERE mind = ?1 AND at >= ?2 AND at < ?3 AND {filter} \
         ORDER BY at DESC LIMIT 1"
    );
    let mut select = connection.prepare_cached(&query).map_err(backend)?;
    for (mind, start, end) in lineage {
        let (start, end) = (saturated(*start), saturated(*end));
        let row = |row: &rusqlite::Row<'_>| row.get::<_, String>(0);
        let found = match value {
            Some(value) => select.query_row(params![mind.as_str(), start, end, value], row),
            None => select.query_row(params![mind.as_str(), start, end], row),
        };
        if let Some(found) = found.optional().map_err(backend)? {
            return serde_json::from_str(&found).map(Some).map_err(backend);
        }
    }
    Ok(None)
}

/// The index the last summary in a lineage names, or 0.
fn summary_from(connection: &Connection, lineage: &[(Name, u64, u64)]) -> Result<u64, StoreError> {
    let indexed = ("items INDEXED BY summaries", "kind = 'summary'");
    Ok(match last(connection, lineage, indexed, None)? {
        Some(Item::Summary { from, .. }) => from,
        _ => 0,
    })
}

/// The items of a lineage from index `from` that say what its mind knows of
/// its hands and kin, each with its index.
fn known(
    connection: &Connection,
    lineage: &[(Name, u64, u64)],
    from: u64,
) -> Result<Vec<(u64, Item)>, StoreError> {
    let mut select = connection.prepare_cached(KNOWN).map_err(backend)?;
    let mut known = Vec::new();
    for (mind, start, end) in lineage.iter().rev() {
        let start = (*start).max(from);
        if start >= *end {
            continue;
        }
        let end = saturated(*end);
        let rows = select
            .query_map(params![mind.as_str(), saturated(start), end], |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
            })
            .map_err(backend)?;
        for row in rows {
            let (at, item) = row.map_err(backend)?;
            let item = serde_json::from_str(&item).map_err(backend)?;
            known.push((unsigned(at)?, item));
        }
    }
    Ok(known)
}

/// How an item is read: whole, or with the data of its images left out.
#[derive(Clone, Copy)]
enum Reading {
    Whole,
    Listed,
}

/// The items of a lineage from index `from`, `limit` of them at the most.
///
/// Listed, each item lets go of its images' data as soon as it is read,
/// so a page holds the data of one image at a time and never all of
/// them. (The library is built without its JSON functions, which would
/// leave the data in the file.)
fn items(
    connection: &Connection,
    lineage: &[(Name, u64, u64)],
    (from, limit): (u64, usize),
    reading: Reading,
) -> Result<Vec<Item>, StoreError> {
    let mut select = connection
        .prepare_cached(
            "SELECT item FROM items WHERE mind = ?1 AND at >= ?2 AND at < ?3 ORDER BY at LIMIT ?4",
        )
        .map_err(backend)?;
    let mut items = Vec::new();
    for (mind, start, end) in lineage.iter().rev() {
        let start = (*start).max(from);
        let left = i64::try_from(limit - items.len()).unwrap_or(i64::MAX);
        if start >= *end || left == 0 {
            continue;
        }
        let end = saturated(*end);
        let mut rows = select
            .query(params![mind.as_str(), saturated(start), end, left])
            .map_err(backend)?;
        while let Some(row) = rows.next().map_err(backend)? {
            let text = row.get_ref(0).map_err(backend)?.as_str().map_err(backend)?;
            let mut item: Item = serde_json::from_str(text).map_err(backend)?;
            if matches!(reading, Reading::Listed) {
                item.shed_image_data();
            }
            items.push(item);
        }
    }
    Ok(items)
}

impl Store for SqliteStore {
    fn create(&self, mind: &MindRecord, items: &[Item]) -> Result<(), StoreError> {
        let rows = rows(items)?;
        let now = now()?;
        let mut connection = self.lock();
        let transaction = connection.transaction().map_err(backend)?;
        match record(&transaction, &mind.name)? {
            Some(made) if made == *mind => return Ok(()),
            Some(_) => return Err(StoreError::Exists(mind.name.clone())),
            None => {}
        }
        let (parent, inherited) = match mind.origin.shares() {
            None => (None, 0),
            Some((parent, inherited)) => {
                if length(&transaction, parent)? < inherited {
                    return Err(StoreError::Short {
                        parent: parent.clone(),
                        inherited,
                    });
                }
                (Some(parent.as_str()), inherited)
            }
        };
        let (record, digest) = insert_settings(&transaction, mind)?;
        transaction
            .execute(
                "INSERT INTO minds (name, parent, inherited, record, settings) \
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![
                    mind.name.as_str(),
                    parent,
                    signed(inherited)?,
                    record,
                    digest
                ],
            )
            .map_err(backend)?;
        insert_items(&transaction, &mind.name, inherited, &rows, now)?;
        transaction.commit().map_err(backend)
    }

    fn delete(&self, names: &[Name]) -> Result<(), StoreError> {
        let ended = rows(&[Item::Ended])?;
        let now = now()?;
        let mut connection = self.lock();
        let transaction = connection.transaction().map_err(backend)?;
        if let Some((mind, by)) = sharing(&transaction, names)? {
            return Err(StoreError::Shared { mind, by });
        }
        for name in names {
            let (record, digest) = insert_settings(&transaction, &MindRecord::root(name.clone()))?;
            let left = transaction
                .execute(
                    "UPDATE minds SET parent = NULL, inherited = 0, record = ?2, settings = ?3 \
                     WHERE name = ?1",
                    params![name.as_str(), record, digest],
                )
                .map_err(backend)?;
            if left == 0 {
                return Err(StoreError::Missing(name.clone()));
            }
            transaction
                .execute("DELETE FROM items WHERE mind = ?1", params![name.as_str()])
                .map_err(backend)?;
            insert_items(&transaction, name, 0, &ended, now)?;
        }
        // A system prompt goes with the last mind made with it.
        transaction
            .execute(
                "DELETE FROM settings WHERE digest NOT IN (SELECT settings FROM minds)",
                [],
            )
            .map_err(backend)?;
        // From here nothing reads: no read finds a mind deleted part-way
        // through it, and the log, which still holds the pages as they were,
        // can be emptied.
        let _reading = self.reader.as_ref().map(|reader| reader.lock());
        transaction.commit().map_err(backend)?;
        // The minds are deleted, whatever becomes of the log.
        empty_log(
            &connection,
            "the deleted text may stay in it, and in the file, until the next delete or start",
        );
        Ok(())
    }

    fn append(&self, name: &Name, items: &[Item]) -> Result<(), StoreError> {
        let rows = rows(items);
        let mut appends = self.appends.lock().unwrap_or_else(PoisonError::into_inner);
        appends.arrived += 1;
        let ticket = appends.arrived;
        appends.waiting.push(Waiting {
            ticket,
            name: name.clone(),
            rows: rows?,
        });
        loop {
            // A commit that took this append has ended.
            if let Some(at) = appends.ended.iter().position(|(ended, _)| *ended == ticket) {
                return appends.ended.swap_remove(at).1;
            }
            if appends.committing {
                let woken = self.committed.wait(appends);
                appends = woken.unwrap_or_else(PoisonError::into_inner);
                continue;
            }
            // Nobody is committing, so this thread does: everything that
            // waits, its own append among it, in one commit.
            appends.committing = true;
            let batch = std::mem::take(&mut appends.waiting);
            drop(appends);
            let ended = self.commit(&batch);
            appends = self.appends.lock().unwrap_or_else(PoisonError::into_inner);
            appends.ended.extend(ended);
            appends.committing = false;
            self.committed.notify_all();
        }
    }

    fn read(&self, name: &Name, from: u64, limit: usize) -> Result<Vec<Item>, StoreError> {
        let connection = self.reading();
        items(
            &connection,
            &lineage(&connection, name)?,
            (from, limit),
            Reading::Whole,
        )
    }

    fn listed(&self, name: &Name, from: u64, limit: usize) -> Result<Vec<Item>, StoreError> {
        let connection = self.reading();
        items(
            &connection,
            &lineage(&connection, name)?,
            (from, limit),
            Reading::Listed,
        )
    }

    fn last(&self, name: &Name, kind: &str, before: u64) -> Result<Option<Item>, StoreError> {
        let connection = self.reading();
        let lineage = self::before(lineage(&connection, name)?, before);
        // A summary is found by the index of them, however long the
        // history. Any other kind is searched for from the end.
        if kind == "summary" {
            let indexed = ("items INDEXED BY summaries", "kind = 'summary'");
            return last(&connection, &lineage, indexed, None);
        }
        last(&connection, &lineage, ("items", "kind = ?4"), Some(kind))
    }

    fn tail_at(&self, name: &Name, at: u64) -> Result<(u64, Vec<Item>), StoreError> {
        let connection = self.reading();
        let lineage = before(lineage(&connection, name)?, at);
        let from = summary_from(&connection, &lineage)?;
        let mut tail = items(&connection, &lineage, (from, usize::MAX), Reading::Listed)?;
        // Read again whole, one at a time, from where the window may show an
        // image.
        let shown_from = images_shown_from(from, &tail);
        for (at, item) in (from..).zip(&mut tail) {
            if at >= shown_from
                && item.has_images()
                && let Some(whole) = items(&connection, &lineage, (at, 1), Reading::Whole)?.pop()
            {
                *item = whole;
            }
        }
        Ok((from, tail))
    }

    fn recent(&self, name: &Name) -> Result<Latest, StoreError> {
        let connection = self.reading();
        let lineage = lineage(&connection, name)?;
        let step = ("items", "kind = 'step'");
        let from = match last(&connection, &lineage, step, None)? {
            Some(Item::Step { seen, .. }) => seen,
            _ => 0,
        };
        let known = known(&connection, &lineage, summary_from(&connection, &lineage)?)?;
        Ok(Latest {
            known: known.into_iter().filter(|(at, _)| *at < from).collect(),
            from,
            items: items(&connection, &lineage, (from, usize::MAX), Reading::Listed)?,
        })
    }

    fn known(&self, name: &Name) -> Result<Vec<(u64, Item)>, StoreError> {
        let connection = self.reading();
        let lineage = lineage(&connection, name)?;
        known(&connection, &lineage, summary_from(&connection, &lineage)?)
    }

    fn prompt(&self, name: &Name, key: &str) -> Result<Option<String>, StoreError> {
        let connection = self.reading();
        let lineage = lineage(&connection, name)?;
        let indexed = ("items INDEXED BY keys", "key = ?4");
        Ok(match last(&connection, &lineage, indexed, Some(key))? {
            Some(Item::Prompt { text, .. }) => Some(text),
            _ => None,
        })
    }

    fn live(&self) -> Result<Vec<Name>, StoreError> {
        let connection = self.reading();
        let mut select = connection
            .prepare_cached(
                // Searched in the index of what minds know, not every item:
                // its kinds are said again so that SQLite may use it.
                "SELECT name FROM minds WHERE NOT EXISTS (SELECT 1 FROM items INDEXED BY knowing \
                 WHERE items.mind = minds.name AND items.kind = 'ended' \
                 AND items.kind IN ('summary', 'attached', 'cloned', 'released', 'forked', \
                 'parted', 'branched', 'ended', 'call', 'returned')) ORDER BY made",
            )
            .map_err(backend)?;
        let rows = select
            .query_map([], |row| row.get::<_, String>(0))
            .map_err(backend)?;
        rows.map(|row| stored_name(row.map_err(backend)?)).collect()
    }

    fn minds(&self) -> Result<Vec<MindRecord>, StoreError> {
        // Read where a delete, which removes settings, cannot come between.
        let connection = self.lock();
        let mut select = connection
            .prepare_cached("SELECT record, settings FROM minds ORDER BY made")
            .map_err(backend)?;
        let rows = select
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })
            .map_err(backend)?;
        let minds = rows.collect::<Result<Vec<_>, _>>().map_err(backend)?;
        // Each settings once, shared by every mind made with them.
        let mut shared = HashMap::new();
        let mut select = connection
            .prepare_cached("SELECT digest, settings FROM settings")
            .map_err(backend)?;
        let rows = select
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })
            .map_err(backend)?;
        for row in rows {
            let (digest, settings) = row.map_err(backend)?;
            let settings: MindSettings = serde_json::from_str(&settings).map_err(backend)?;
            shared.insert(digest, Arc::new(settings));
        }
        minds
            .into_iter()
            .map(|(record, digest)| {
                let settings = shared.get(&digest).cloned();
                let settings = settings.ok_or_else(|| backend("a mind's settings are missing"))?;
                with_settings(&record, settings)
            })
            .collect()
    }
}

fn backend(error: impl std::fmt::Display) -> StoreError {
    StoreError::Backend(error.to_string())
}

fn stored_name(name: String) -> Result<Name, StoreError> {
    Name::new(name).map_err(backend)
}

fn signed(index: u64) -> Result<i64, StoreError> {
    i64::try_from(index).map_err(backend)
}

/// An index to read from or to: one past `i64::MAX` is past every row.
fn saturated(index: u64) -> i64 {
    i64::try_from(index).unwrap_or(i64::MAX)
}

fn unsigned(index: i64) -> Result<u64, StoreError> {
    u64::try_from(index).map_err(backend)
}

#[cfg(test)]
mod tests {
    use mensor_mind::{KNOWING, Origin};

    use super::*;

    fn name(s: &str) -> Name {
        Name::new(s).unwrap()
    }

    fn prompt(text: &str) -> Item {
        Item::Prompt {
            key: None,
            text: text.into(),
            from: None,
        }
    }

    fn texts(items: &[Item]) -> Vec<&str> {
        items
            .iter()
            .map(|item| match item {
                Item::Prompt { text, .. } => text.as_str(),
                _ => panic!("not a prompt"),
            })
            .collect()
    }

    fn record(mind: &str, origin: Origin) -> MindRecord {
        MindRecord {
            name: name(mind),
            origin,
            settings: std::sync::Arc::default(),
        }
    }

    fn root(store: &SqliteStore, mind: &str, items: &[&str]) {
        store.create(&record(mind, Origin::Root), &[]).unwrap();
        let items: Vec<_> = items.iter().map(|text| prompt(text)).collect();
        store.append(&name(mind), &items).unwrap();
    }

    mensor_mind::store_suite!(SqliteStore::in_memory().unwrap());

    #[test]
    fn a_mind_in_a_file_is_read_whole_as_it_is_deleted() {
        let dir = tempfile::tempdir().unwrap();
        let store = SqliteStore::open(dir.path().join("mensor.sqlite")).unwrap();
        mensor_mind::suite::a_mind_read_as_it_is_deleted_is_always_an_ended_one(&store);
    }

    fn fork(store: &SqliteStore, mind: &str, parent: &str, inherited: u64) {
        let origin = Origin::Fork {
            parent: name(parent),
            inherited,
        };
        store.create(&record(mind, origin), &[]).unwrap();
    }

    #[test]
    fn a_row_says_when_it_was_stored_and_what_it_is() {
        let store = SqliteStore::in_memory().unwrap();
        root(&store, "a1", &["0"]);
        let (time, kind): (i64, String) = store
            .lock()
            .query_row("SELECT time, kind FROM items", [], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })
            .unwrap();
        // After 2025, in milliseconds.
        assert!(time > 1_735_689_600_000, "{time}");
        assert_eq!(kind, "prompt");
    }

    #[test]
    fn a_read_of_a_file_sees_every_append_and_waits_for_no_writer() {
        let dir = tempfile::tempdir().unwrap();
        let store = SqliteStore::open(dir.path().join("mensor.sqlite")).unwrap();
        root(&store, "a1", &["0"]);
        for index in 1..20 {
            store
                .append(&name("a1"), &[prompt(&index.to_string())])
                .unwrap();
            let read = store.read(&name("a1"), 0, usize::MAX).unwrap();
            assert_eq!(read.len(), index + 1);
        }
        fork(&store, "b7", "a1", 5);
        assert_eq!(store.minds().unwrap().len(), 2);

        // While something holds the connection that writes, as a commit
        // does for as long as the disk takes, a read is still answered.
        let writing = store.lock();
        assert_eq!(store.read(&name("b7"), 0, usize::MAX).unwrap().len(), 5);
        assert_eq!(store.tail(&name("a1")).unwrap().1.len(), 20);
        drop(writing);

        // The connection that reads writes nothing.
        let refused = store.reading().execute("DELETE FROM items", []);
        assert!(refused.is_err());
    }

    #[test]
    fn a_file_another_host_holds_is_refused_until_it_lets_go() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mensor.sqlite");
        let first = SqliteStore::open(&path).unwrap();
        let link = dir.path().join("link.sqlite");
        std::os::unix::fs::symlink(&path, &link).unwrap();
        for name in [&path, &link] {
            let refused = SqliteStore::open(name).unwrap_err();
            assert!(
                refused.to_string().contains("another mensor host"),
                "{refused}"
            );
        }
        drop(first);
        SqliteStore::open(&path).unwrap();
    }

    #[test]
    fn a_file_that_holds_other_tables_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("old.sqlite");
        let old = Connection::open(&path).unwrap();
        old.execute_batch("CREATE TABLE items (owner TEXT, at INTEGER, item TEXT)")
            .unwrap();
        drop(old);
        let refused = SqliteStore::open(&path).unwrap_err();
        assert!(refused.to_string().contains("new file"), "{refused}");
    }

    #[test]
    fn the_kinds_read_as_known_are_those_a_mind_knows_by() {
        let kinds = |sql: &str| -> Vec<String> {
            let listed = sql.split("IN (").nth(1).unwrap().split(')').next().unwrap();
            listed
                .split(',')
                .map(|kind| kind.trim().trim_matches(['\'', '\\']).trim().to_owned())
                .filter(|kind| !kind.is_empty())
                .collect()
        };
        assert_eq!(kinds(SCHEMA), KNOWING);
        assert_eq!(kinds(KNOWN), KNOWING);
    }

    #[test]
    fn a_fork_stores_only_its_own_rows() {
        let store = SqliteStore::in_memory().unwrap();
        root(&store, "a1", &["0", "1", "2"]);
        fork(&store, "b7", "a1", 2);
        store.append(&name("b7"), &[prompt("b2")]).unwrap();
        let own: i64 = store
            .lock()
            .query_row("SELECT COUNT(*) FROM items WHERE mind = 'b7'", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(own, 1);
        assert_eq!(
            texts(&store.read(&name("b7"), 0, usize::MAX).unwrap()),
            ["0", "1", "b2"]
        );
    }

    #[test]
    fn what_a_deleted_mind_was_told_is_in_neither_the_file_nor_its_log() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mensor.sqlite");
        let store = SqliteStore::open(&path).unwrap();
        let mut m = record("m", Origin::Root);
        m.settings = Arc::new(MindSettings {
            system: Some("a private role".into()),
            ..MindSettings::default()
        });
        store.create(&m, &[]).unwrap();
        root(&store, "kept", &["mine"]);
        let private = ["a private word", &"a private page".repeat(1000)].map(prompt);
        store.append(&name("m"), &private).unwrap();
        let held = |text: &str| {
            ["mensor.sqlite", "mensor.sqlite-wal"].iter().any(|file| {
                let bytes = std::fs::read(dir.path().join(file)).unwrap();
                bytes.windows(text.len()).any(|at| at == text.as_bytes())
            })
        };
        assert!(held("a private"));
        store.delete(&[name("m")]).unwrap();
        assert!(!held("a private"));
        assert!(held("mine"));
    }

    #[test]
    fn everything_is_there_when_the_file_is_opened_again() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mensor.sqlite");
        {
            let store = SqliteStore::open(&path).unwrap();
            root(&store, "a1", &["0", "1"]);
            fork(&store, "b7", "a1", 1);
            store.append(&name("b7"), &[prompt("b1")]).unwrap();
        }
        let store = SqliteStore::open(&path).unwrap();
        assert_eq!(store.minds().unwrap().len(), 2);
        assert_eq!(
            texts(&store.read(&name("b7"), 0, usize::MAX).unwrap()),
            ["0", "b1"]
        );
        store.append(&name("b7"), &[prompt("b2")]).unwrap();
        assert_eq!(
            texts(&store.read(&name("b7"), 1, usize::MAX).unwrap()),
            ["b1", "b2"]
        );
    }
}
