use std::process::Command;

#[test]
fn linux_terminal_and_provider_contracts() {
    let status = Command::new("python3")
        .arg(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/cli.py"))
        .arg(env!("CARGO_BIN_EXE_ai"))
        .status()
        .expect("python3 is required to run the PTY integration tests");
    assert!(status.success());
}
