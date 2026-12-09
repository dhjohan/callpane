use std::process::Command;

fn bin() -> Command {
    Command::new(env!("CARGO_BIN_EXE_callpane"))
}

#[test]
fn version_flag_prints_version() {
    let output = bin()
        .arg("--version")
        .output()
        .expect("callpane should run");
    assert!(output.status.success());
    assert!(String::from_utf8_lossy(&output.stdout).starts_with("callpane 0.1.0"));
}

#[test]
fn unknown_flag_exits_two() {
    let output = bin()
        .arg("--definitely-not-a-flag")
        .output()
        .expect("callpane should run");
    assert_eq!(output.status.code(), Some(2));
    assert!(!output.stderr.is_empty());
}

#[test]
fn help_flag_exits_zero() {
    let output = bin().arg("--help").output().expect("callpane should run");
    assert!(output.status.success());
    assert!(String::from_utf8_lossy(&output.stdout).contains("Usage: callpane"));
}
