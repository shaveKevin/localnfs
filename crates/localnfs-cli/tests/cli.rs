//! Process-level checks that need no image, device or mount.
use std::process::Command;

fn run(arg: &str) -> String {
    let out = Command::new(env!("CARGO_BIN_EXE_localnfs"))
        .arg(arg)
        .output()
        .unwrap();
    assert!(out.status.success(), "{arg}: {:?}", out.status);
    String::from_utf8(out.stdout).unwrap()
}

#[test]
fn version_and_help_exit_cleanly() {
    let expected = format!("localnfs {}\n", env!("CARGO_PKG_VERSION"));
    assert_eq!(run("--version"), expected);
    assert_eq!(run("-V"), expected);
    let help = run("--help");
    assert!(help.starts_with("localnfs "));
    assert!(help.contains("--version"));
}
