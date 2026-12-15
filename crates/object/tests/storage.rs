//! What a storage reads whole, and what it reads without image data.

use std::cell::RefCell;

use mensor_hand::Core;
use mensor_mind::{Image, Item, Media, Outcome};
use mensor_object::{
    MemoryStorage, Storage, StorageError, Stored, image_data, window, with_image_data,
};
use serde_json::json;

fn image(data: &str) -> Image {
    Image {
        bytes: u64::try_from(data.len() / 4 * 3).unwrap(),
        sha256: "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855".into(),
        media: Media {
            media_type: "image/png".into(),
            width: 1,
            height: 1,
            data: data.into(),
        },
    }
}

fn shown(tool_use: &str, data: &[&str]) -> Item {
    Item::Outcome {
        tool_use: tool_use.into(),
        call: Some(1),
        outcome: Outcome::Shown {
            output: json!({"drawn": true}),
            media: data.iter().map(|data| image(data)).collect(),
        },
    }
}

/// The data of each image `item` carries.
fn data(item: &Item) -> Vec<&str> {
    match item {
        Item::Outcome {
            outcome: Outcome::Shown { media, .. },
            ..
        } => media
            .iter()
            .map(|image| image.media.data.as_str())
            .collect(),
        _ => Vec::new(),
    }
}

#[test]
fn image_data_is_kept_apart_and_put_back_whole() {
    let item = shown("tu_1", &["AAAA", "BBBB"]);
    let kept = image_data(&item).unwrap();
    assert_eq!(kept, r#"["AAAA","BBBB"]"#);
    let bare = item.without_image_data();
    assert_eq!(data(&bare), ["", ""]);
    assert_eq!(with_image_data(bare, &kept).unwrap(), item);
    assert_eq!(image_data(&Item::Trimmed { before: 1 }), None);
}

#[test]
fn image_data_that_does_not_fit_its_item_is_an_error() {
    let bare = shown("tu_1", &["AAAA", "BBBB"]).without_image_data();
    let error = with_image_data(bare.clone(), r#"["AAAA"]"#).unwrap_err();
    assert!(error.0.contains("2 images"), "{error}");
    assert!(with_image_data(bare, "not json").is_err());
    assert!(with_image_data(Item::Trimmed { before: 1 }, "[]").is_err());
}

#[test]
fn a_memory_storage_lists_images_without_their_data() {
    let mut storage = MemoryStorage::new();
    let item = shown("tu_1", &["AAAA"]);
    storage.append(std::slice::from_ref(&item)).unwrap();
    assert_eq!(storage.listed(0, 1).unwrap(), [item.without_image_data()]);
    assert_eq!(storage.read(0, 1).unwrap(), [item]);
}

/// A storage that counts the items it reads whole.
struct Counting {
    inner: MemoryStorage,
    whole: RefCell<Vec<u64>>,
}

impl Storage for Counting {
    fn load(&mut self) -> Result<Stored, StorageError> {
        self.inner.load()
    }

    fn append(&mut self, items: &[Item]) -> Result<(), StorageError> {
        self.inner.append(items)
    }

    fn keep(&mut self, hand: &Core) -> Result<(), StorageError> {
        self.inner.keep(hand)
    }

    fn read(&self, from: u64, limit: usize) -> Result<Vec<Item>, StorageError> {
        self.whole.borrow_mut().push(from);
        self.inner.read(from, limit)
    }

    fn listed(&self, from: u64, limit: usize) -> Result<Vec<Item>, StorageError> {
        self.inner.listed(from, limit)
    }

    fn prompt(&self, key: &str) -> Result<Option<String>, StorageError> {
        self.inner.prompt(key)
    }
}

#[test]
fn a_window_reads_whole_only_the_images_it_may_still_show() {
    let mut storage = Counting {
        inner: MemoryStorage::new(),
        whole: RefCell::new(Vec::new()),
    };
    let left_out = shown("tu_1", &["AAAA"]);
    let still_shown = shown("tu_2", &["BBBB"]);
    storage
        .append(&[
            left_out.clone(),
            Item::ImagesTrimmed { before: 1 },
            still_shown.clone(),
        ])
        .unwrap();

    let items = window(&storage, 0).unwrap();
    assert_eq!(*storage.whole.borrow(), [2], "only the image still shown");
    assert_eq!(items[0], left_out.without_image_data());
    assert_eq!(items[2], still_shown);

    // A memory storage opens with the same window.
    let stored = storage.inner.load().unwrap();
    assert_eq!(stored.from, 0);
    assert_eq!(data(&stored.items[0]), [""]);
    assert_eq!(data(&stored.items[2]), ["BBBB"]);
}
