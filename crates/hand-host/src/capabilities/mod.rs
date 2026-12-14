//! Capabilities for a hand on a real machine.

mod browser;
mod capture;
mod clone;
mod commands;
mod files;
pub mod screen;

pub use browser::{Allow, Browser, BrowserSettings};
pub use clone::{Cloning, Copied, Spawn, Started, copies, remove_tree};
pub use commands::Commands;
pub use files::Disk;
pub use mensor_hand::Files;
