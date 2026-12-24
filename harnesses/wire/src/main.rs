//! wire-harness: the wire between two programs, recorded and broken, behind the harness contract.

fn main() {
    std::process::exit(harness_kit::cli::main::<wire_harness::Wire>())
}
