//! Capabilities for a hand on a real machine.

mod capture;
mod clone;
mod commands;
mod files;
mod harness;

pub use clone::{Cloning, Copied, Spawn, Started, copies, copy_of, remove_tree};
pub use commands::Commands;
pub use files::Disk;
pub use harness::{Harness, Launch, stop_all};
pub use mensor_hand::Files;
