//! Standalone app-bundled entry point for isolated managed routing evaluations.
use devworks_engine::trials::worker;
use std::ffi::OsStr;

fn main() {
    if !std::env::args_os().skip(1).eq([OsStr::new(worker::ARG)]) {
        eprintln!("devworks: unsupported trial worker invocation");
        std::process::exit(2);
    }
    if let Err(reason) = worker::run(std::io::stdin().lock(), std::io::stdout().lock()) {
        eprintln!("devworks: {reason}");
        std::process::exit(2);
    }
}
