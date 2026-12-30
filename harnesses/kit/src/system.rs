//! What the kit asks of the operating system, in one module for each, with the same functions: how a daemon is started
//! under its keeper and everything it started is found and ended, how a process is told from another that takes its pid,
//! and what wakes a daemon that waits.

#[cfg(not(target_os = "macos"))]
mod linux;
#[cfg(target_os = "macos")]
mod macos;

#[cfg(not(target_os = "macos"))]
pub use linux::*;
#[cfg(target_os = "macos")]
pub use macos::*;

/// What there is of a pid.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Found {
    /// A process that runs, and what tells it from any other that has had the pid or will: see `Record::start`.
    Runs(u64),
    /// One that the system does not show.
    Hidden,
    /// None, or one that has exited and is not reaped yet.
    Nothing,
}
