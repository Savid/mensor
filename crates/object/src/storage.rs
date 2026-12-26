use std::cell::RefCell;
use std::rc::Rc;

use mensor_hand::Core;
use mensor_mind::{Item, MindSettings, images_shown_from, prompt_under, tail_from};

/// Why an object's storage could not do something.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct StorageError(pub String);

/// What an object is opened with.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Stored {
    /// The index of the first of `items` in the history.
    pub from: u64,
    /// The end of the history, oldest first: the items from the index its
    /// last summary names, or all of it when it holds no summary. An image no
    /// window shows is without its data: see [`tail`].
    pub items: Vec<Item>,
    /// What the hand remembered, if a mind was ever started.
    pub hand: Option<Core>,
    /// The settings the mind was made with.
    pub made: MindSettings,
}

/// Where one object keeps its history and what its hand remembers.
///
/// An object writes in a fixed order: an item is appended before anything
/// it describes is done. A storage that commits several writes together
/// only makes that stronger: a call made between two commits is then stored
/// with its outcome or not at all.
///
/// A storage holds every item, and an object only the end of its history,
/// so a storage also answers what the object no longer can.
pub trait Storage {
    /// The end of the history, and what the hand remembers.
    fn load(&mut self) -> Result<Stored, StorageError>;

    /// Keeps the start of a mind, all of it or none: its hand and the settings it
    /// is made with.
    fn start(&mut self, hand: &Core, made: &MindSettings) -> Result<(), StorageError>;

    /// Deletes all that is stored but the name of the mind, all of it or none:
    /// what is left is an ended mind made with nothing, whose one item is
    /// [`Item::Ended`], and `hand`, which remembers nothing.
    fn clear(&mut self, hand: &Core) -> Result<(), StorageError>;

    /// Adds these items to the end of the history.
    fn append(&mut self, items: &[Item]) -> Result<(), StorageError>;

    /// Replaces what the hand remembers.
    fn keep(&mut self, hand: &Core) -> Result<(), StorageError>;

    /// The history from index `from`, `limit` items of it at the most, its
    /// images without their data. A history's images are more than an object has
    /// memory for, so a storage lets go of each item's as it reads it.
    fn read(&self, from: u64, limit: usize) -> Result<Vec<Item>, StorageError>;

    /// The item at index `at`, whole.
    fn item(&self, at: u64) -> Result<Option<Item>, StorageError>;

    /// The text of the prompt the history holds under `key`.
    fn prompt(&self, key: &str) -> Result<Option<String>, StorageError>;
}

/// The history in `storage` from index `from`, where [`Stored::items`] starts:
/// the images its window may show whole, and no other's data.
pub fn tail(storage: &impl Storage, from: u64) -> Result<Vec<Item>, StorageError> {
    let mut items = storage.read(from, usize::MAX)?;
    let shown_from = images_shown_from(from, &items);
    for (at, item) in (from..).zip(&mut items) {
        if at >= shown_from
            && item.has_images()
            && let Some(whole) = storage.item(at)?
        {
            *item = whole;
        }
    }
    Ok(items)
}

/// A storage in memory, for tests and for trying an object without a
/// database. Its clones share what is stored, so an object opened over a
/// clone carries on where the last one stopped.
#[derive(Clone, Debug, Default)]
pub struct MemoryStorage {
    stored: Rc<RefCell<Stored>>,
}

impl MemoryStorage {
    /// A storage that holds nothing.
    pub fn new() -> Self {
        Self::default()
    }

    /// Everything stored so far: the whole history, from its first item.
    pub fn stored(&self) -> Stored {
        self.stored.borrow().clone()
    }
}

impl Storage for MemoryStorage {
    fn load(&mut self) -> Result<Stored, StorageError> {
        let stored = self.stored.borrow();
        let from = tail_from(&stored.items);
        let (hand, made) = (stored.hand.clone(), stored.made.clone());
        drop(stored);
        Ok(Stored {
            from,
            items: tail(self, from)?,
            hand,
            made,
        })
    }

    fn start(&mut self, hand: &Core, made: &MindSettings) -> Result<(), StorageError> {
        let mut stored = self.stored.borrow_mut();
        stored.hand = Some(hand.clone());
        stored.made = made.clone();
        Ok(())
    }

    fn clear(&mut self, hand: &Core) -> Result<(), StorageError> {
        self.stored.replace(Stored {
            items: vec![Item::Ended],
            hand: Some(hand.clone()),
            ..Stored::default()
        });
        Ok(())
    }

    fn append(&mut self, items: &[Item]) -> Result<(), StorageError> {
        self.stored.borrow_mut().items.extend_from_slice(items);
        Ok(())
    }

    fn keep(&mut self, hand: &Core) -> Result<(), StorageError> {
        self.stored.borrow_mut().hand = Some(hand.clone());
        Ok(())
    }

    fn read(&self, from: u64, limit: usize) -> Result<Vec<Item>, StorageError> {
        let stored = self.stored.borrow();
        let from = usize::try_from(from).unwrap_or(usize::MAX);
        let items = stored.items.iter().skip(from).take(limit);
        Ok(items.map(Item::without_image_data).collect())
    }

    fn item(&self, at: u64) -> Result<Option<Item>, StorageError> {
        let at = usize::try_from(at).unwrap_or(usize::MAX);
        Ok(self.stored.borrow().items.get(at).cloned())
    }

    fn prompt(&self, key: &str) -> Result<Option<String>, StorageError> {
        let stored = self.stored.borrow();
        Ok(prompt_under(&stored.items, key).map(str::to_owned))
    }
}
