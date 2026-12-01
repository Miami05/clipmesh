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
    assert_eq!(String::from_utf8_lossy(&out.stdout), "clipd 0.0.1\n");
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

#[test]
fn sync_with_invalid_code_fails() {
    let out = clipd(&["sync", "not-a-real-code"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stderr).contains("invalid connection code"));
}

#[test]
fn usage_lists_sync() {
    let out = clipd(&["--bogus"]);
    assert!(String::from_utf8_lossy(&out.stderr).contains("clipd sync"));
}
