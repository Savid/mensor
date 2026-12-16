//! The android-harness program: harness-kit's command line over [`android_harness`].

#![forbid(unsafe_code)]

fn main() {
    std::process::exit(harness_kit::cli::main::<android_harness::Phone>());
}
