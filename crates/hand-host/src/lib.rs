//! A hand on a real machine.
//!
//! This crate runs a [`mensor_hand::Core`] natively. The driver reaches the
//! mind's host through a [`Dial`], says hello, starts the calls it is sent
//! and holds their results. When the connection drops it dials again, and
//! the calls it was running carry on meanwhile. [`WebSocket`] is the dial
//! for a host across a network; a host in the same process supplies its own.
//!
//! It also has the first capabilities a hand on a machine wants:
//! [`capabilities::Commands`] runs shell commands, [`capabilities::Files`]
//! reads and writes files, and [`capabilities::Cloning`] copies the hand's
//! directory and starts a hand on each copy, for the mind's `fork`,
//! `spawn` and `clone_hand`. [`capabilities::Harness`] offers the commands of a
//! harness, a program that keeps harness-kit's contract.

pub mod capabilities;
mod driver;
mod transport;

pub use driver::{Backoff, Config, Ended, Error, Handle, boot, start};
pub use transport::{BoxFuture, Dial, DialError, Gone, Incoming, Link, WebSocket};
