//! The browser-harness program: harness-kit's command line over [`browser_harness`].

fn main() {
    std::process::exit(harness_kit::cli::main::<browser_harness::Browser>())
}
