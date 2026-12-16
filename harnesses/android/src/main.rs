#![forbid(unsafe_code)]

fn main() {
    std::process::exit(harness_kit::cli::main::<android_harness::Phone>());
}
