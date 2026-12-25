//! The watch-harness program: harness-kit's command line over [`watch_harness`].

#![forbid(unsafe_code)]

fn main() {
    std::process::exit(harness_kit::cli::main::<watch_harness::Watch>());
}
