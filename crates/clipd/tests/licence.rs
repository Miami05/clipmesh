use std::process::Command;

#[test]
fn every_crate_is_dual_licensed() {
    let root = concat!(env!("CARGO_MANIFEST_DIR"), "/../..");
    let out = Command::new(env!("CARGO"))
        .args(["metadata", "--no-deps", "--format-version", "1"])
        .current_dir(root)
        .output()
        .expect("failed to run cargo metadata");
    assert!(out.status.success());
    let json = String::from_utf8_lossy(&out.stdout);
    let count = json.matches("\"license\":\"MIT OR Apache-2.0\"").count();
    assert_eq!(count, 4, "every workspace crate must be MIT OR Apache-2.0");
}
