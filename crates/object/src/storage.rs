use std::cell::RefCell;
use std::rc::Rc;

use mensor_hand::Core;
use mensor_mind::{Item, Outcome, images_shown_from, prompt_under, tail_from};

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
    /// last summary names, or all of it when it holds no summary.
    pub items: Vec<Item>,
    /// What the hand remembered, if a hand was ever kept.
    pub hand: Option<Core>,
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

    /// Adds these items to the end of the history.
    fn append(&mut self, items: &[Item]) -> Result<(), StorageError>;

    /// Replaces what the hand remembers.
    fn keep(&mut self, hand: &Core) -> Result<(), StorageError>;

    /// The history from index `from`, `limit` items of it at the most.
    fn read(&self, from: u64, limit: usize) -> Result<Vec<Item>, StorageError>;

    /// As [`read`](Storage::read), with the data of every image left out
    /// ([`Item::without_image_data`]): what a history page or an event
    /// needs. A storage that can, leaves the data out as it reads.
    fn listed(&self, from: u64, limit: usize) -> Result<Vec<Item>, StorageError> {
        let mut items = self.read(from, limit)?;
        items.iter_mut().for_each(Item::shed_image_data);
        Ok(items)
    }

    /// The text of the prompt the history holds under `key`.
    fn prompt(&self, key: &str) -> Result<Option<String>, StorageError>;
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
        let hand = stored.hand.clone();
        drop(stored);
        Ok(Stored {
            from,
            items: window(self, from)?,
            hand,
        })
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
        Ok(items.cloned().collect())
    }

    fn listed(&self, from: u64, limit: usize) -> Result<Vec<Item>, StorageError> {
        let stored = self.stored.borrow();
        let from = usize::try_from(from).unwrap_or(usize::MAX);
        let items = stored.items.iter().skip(from).take(limit);
        Ok(items.map(Item::without_image_data).collect())
    }

    fn prompt(&self, key: &str) -> Result<Option<String>, StorageError> {
        let stored = self.stored.borrow();
        Ok(prompt_under(&stored.items, key).map(str::to_owned))
    }
}

/// The end of a history from index `from`, which an object is opened with.
/// Only the images its window may still show keep their data: those of the
/// rest, which a mind lets go of once loaded, are never read whole.
pub fn window<S: Storage + ?Sized>(storage: &S, from: u64) -> Result<Vec<Item>, StorageError> {
    let mut items = storage.listed(from, usize::MAX)?;
    let shown_from = images_shown_from(from, &items);
    for (at, item) in (from..).zip(items.iter_mut()) {
        if at >= shown_from
            && item.has_images()
            && let Some(whole) = storage.read(at, 1)?.pop()
        {
            *item = whole;
        }
    }
    Ok(items)
}

/// The data of each image `item` carries, in order, written as a JSON
/// array: kept apart from the item, which is then stored without it. `None`
/// for an item with no images.
pub fn image_data(item: &Item) -> Option<String> {
    let Item::Outcome {
        outcome: Outcome::Shown { media, .. },
        ..
    } = item
    else {
        return None;
    };
    let data: Vec<&str> = media
        .iter()
        .map(|image| image.media.data.as_str())
        .collect();
    Some(serde_json::Value::from(data).to_string())
}

/// `item` with the data [`image_data`] kept apart put back, one string for
/// each of its images.
///
/// # Errors
///
/// When `data` is not such an array, or does not hold one string for each
/// image `item` carries.
pub fn with_image_data(mut item: Item, data: &str) -> Result<Item, StorageError> {
    let data: Vec<String> = serde_json::from_str(data).map_err(|error| {
        StorageError(format!("an item's image data is not stored whole: {error}"))
    })?;
    let Item::Outcome {
        outcome: Outcome::Shown { media, .. },
        ..
    } = &mut item
    else {
        return Err(StorageError(
            "image data is stored for an item with no images".into(),
        ));
    };
    if media.len() != data.len() {
        return Err(StorageError(format!(
            "an item with {} images has data stored for {}",
            media.len(),
            data.len()
        )));
    }
    for (image, data) in media.iter_mut().zip(data) {
        image.media.data = data;
    }
    Ok(item)
}
