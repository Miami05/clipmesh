//! clipd — the clipmesh command-line tool and (later) background daemon.

use std::ffi::OsString;
use std::process::ExitCode;

fn main() -> ExitCode {
    // args_os: never panic on arguments that are not valid Unicode.
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    match args.as_slice() {
        [flag] if flag == "--version" => {
            println!("clipd {}", env!("CARGO_PKG_VERSION"));
            ExitCode::SUCCESS
        }
        _ => {
            eprintln!("usage: clipd --version");
            ExitCode::from(2)
        }
    }
}
