//! `harness-kit-conformance <harness-binary>`: checks a harness against the contract and prints each check.

#![forbid(unsafe_code)]

use std::io::Write;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let bin = match harness_kit::conformance::binary_from_args(&args) {
        Ok(bin) => bin,
        Err(usage) => {
            let _ = writeln!(std::io::stderr(), "{usage}");
            std::process::exit(64);
        }
    };
    let report = harness_kit::conformance::check(&bin);
    let mut out = std::io::stdout().lock();
    for (name, result) in &report.results {
        let _ = match result {
            Ok(()) => writeln!(out, "ok   {name}"),
            Err(why) => writeln!(out, "FAIL {name}: {why}"),
        };
    }
    std::process::exit(if report.passed() { 0 } else { 1 });
}
