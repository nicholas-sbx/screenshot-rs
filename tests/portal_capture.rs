//! Exercise the one-off capture command on a headless desktop when available.
//! `cargo test` builds the fake_portal example alongside the CLI. For a
//! targeted run, first build that example with `cargo build --example fake_portal`.
use std::path::Path;
use std::process::Command;

#[test]
fn automatic_screenshot_respects_the_portal() {
    if Command::new("sway").arg("--version").output().is_err() || Command::new("dbus-run-session").arg("--version").output().is_err() {
        eprintln!("skipping CLI portal fixture: sway and dbus-run-session are required");
        return;
    }
    let bin = Path::new(env!("CARGO_BIN_EXE_flatshot-rs"));
    let portal = bin.parent().unwrap().join("examples/fake_portal");
    assert!(portal.is_file(), "build fake_portal before running this test");
    let status = Command::new("bash").arg("tests/portal-screenshot.sh").arg(bin).arg(portal).status().unwrap();
    assert!(status.success(), "screenshot portal fixture: {status}");
}
