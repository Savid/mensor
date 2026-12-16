//! The tty-harness program: harness-kit's command line over [`tty_harness`].

#![forbid(unsafe_code)]

fn main() {
    std::process::exit(harness_kit::cli::main::<tty_harness::Tty>());
}
