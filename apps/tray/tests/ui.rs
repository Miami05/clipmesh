//! Runs the window's JavaScript checks (`tests/ui/*.js`) with node, so they
//! are part of `cargo test`. Without node they are skipped locally, but
//! fail on CI (where node is always installed).

use std::path::Path;
use std::process::Command;

#[test]
fn show_code_never_shows_an_obsolete_code() {
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/ui/show_code.js");
    let out = match Command::new("node").arg(&script).output() {
        Ok(out) => out,
        Err(e) if std::env::var_os("CI").is_none() => {
            eprintln!("skipped: node not found ({e})");
            return;
        }
        Err(e) => panic!("node is needed for the UI checks: {e}"),
    };
    assert!(
        out.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}
