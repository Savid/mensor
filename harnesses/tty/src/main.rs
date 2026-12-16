#![forbid(unsafe_code)]

fn main() {
    std::process::exit(harness_kit::cli::main::<tty_harness::Tty>());
}
