use std::path::Path;
use std::process::Command;

#[test]
fn every_crate_is_dual_licensed() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .expect("workspace root");
    let out = Command::new(env!("CARGO"))
        .args(["metadata", "--no-deps", "--format-version", "1"])
        .current_dir(root)
        .output()
        .expect("failed to run cargo metadata");
    assert!(out.status.success());
    let json = String::from_utf8_lossy(&out.stdout);
    let packages = json.matches("\"manifest_path\":").count();
    let licensed = json.matches("\"license\":\"MIT OR Apache-2.0\"").count();
    assert!(
        packages >= 4,
        "expected at least 4 crates, found {packages}"
    );
    assert_eq!(licensed, packages, "every crate must be MIT OR Apache-2.0");
}
