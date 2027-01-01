//! The codex-harness program: harness-kit's command line over [`codex_harness`], and the command that Codex runs as its
//! hook.

#![forbid(unsafe_code)]

fn main() {
    let mut args = std::env::args_os().skip(1);
    if args.next().is_some_and(|arg| arg == "hook") {
        codex_harness::hooks::tell(args.next(), args.next());
    } else {
        std::process::exit(harness_kit::cli::main::<codex_harness::Codex>());
    }
}
