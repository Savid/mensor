//! amp-harness: Amp threads behind the harness contract.

fn main() {
    std::process::exit(harness_kit::cli::main::<amp_harness::Amp>())
}
