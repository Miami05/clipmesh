use std::process::Command;

fn clipd(args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_clipd"))
        .args(args)
        .output()
        .expect("failed to run clipd")
}

#[test]
fn version_flag_prints_version() {
    let out = clipd(&["--version"]);
    assert!(out.status.success());
    assert_eq!(String::from_utf8_lossy(&out.stdout), "clipd 0.1.0\n");
}

#[test]
fn unknown_arg_prints_usage_and_fails() {
    let out = clipd(&["--bogus"]);
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).starts_with("usage: clipd"));
}

#[test]
fn no_args_prints_usage_and_fails() {
    let out = clipd(&[]);
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).starts_with("usage: clipd"));
}

#[cfg(unix)]
#[test]
fn non_unicode_arg_prints_usage_and_fails() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;
    let out = Command::new(env!("CARGO_BIN_EXE_clipd"))
        .arg(OsStr::from_bytes(&[0xff, 0xfe]))
        .output()
        .expect("failed to run clipd");
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).starts_with("usage: clipd"));
}

#[test]
fn send_without_code_prints_usage() {
    let out = clipd(&["send"]);
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).starts_with("usage: clipd"));
}

#[test]
fn send_with_invalid_code_fails() {
    let out = clipd(&["send", "not-a-real-code"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stderr).contains("invalid connection code"));
}

/// Runs clipd with its own empty config folder.
fn clipd_fresh(name: &str, args: &[&str]) -> std::process::Output {
    let home = std::env::temp_dir().join(format!("clipmesh-cli-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    let out = Command::new(env!("CARGO_BIN_EXE_clipd"))
        .args(args)
        .env("CLIPMESH_HOME", &home)
        .output()
        .expect("failed to run clipd");
    let _ = std::fs::remove_dir_all(&home);
    out
}

fn stderr(out: &std::process::Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

#[test]
fn pair_with_invalid_connection_code_fails() {
    let out = clipd_fresh("badcode", &["pair", "not-a-real-code", "123456"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(stderr(&out).contains("invalid connection code"));
}

#[test]
fn pair_code_must_be_six_digits() {
    let out = clipd_fresh("badpin", &["pair", "12345"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(stderr(&out).contains("6 digits"), "{}", stderr(&out));
}

#[test]
fn sync_without_paired_devices_explains_pairing() {
    let out = clipd_fresh("nopeers", &["sync"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(stderr(&out).contains("clipd pair"), "{}", stderr(&out));
}

#[test]
fn sync_with_passwords_flag_is_accepted_and_typos_are_not() {
    let out = clipd_fresh("nopeers-pw", &["sync", "--with-passwords"]);
    assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
    assert!(stderr(&out).contains("clipd pair"), "{}", stderr(&out));
    let out = clipd_fresh("typo-pw", &["sync", "--with-password"]);
    assert_eq!(
        out.status.code(),
        Some(2),
        "a typo must show usage, not sync without passwords"
    );
}

#[test]
fn devices_and_forget_on_empty_list() {
    let out = clipd_fresh("devices", &["devices"]);
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stdout).contains("no paired devices"));
    let out = clipd_fresh("forget", &["forget", "MacBook"]);
    assert_eq!(out.status.code(), Some(1));
}

#[test]
fn usage_lists_sync() {
    let out = clipd(&["--bogus"]);
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("clipd sync") && err.contains("clipd pair"));
}
