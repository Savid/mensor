//! mensor-harness: a mensor deployment of the session's own, behind the harness contract.

fn main() {
    std::process::exit(harness_kit::cli::main::<mensor_harness::Mensor>())
}
