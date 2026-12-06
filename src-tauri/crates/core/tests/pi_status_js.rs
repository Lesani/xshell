//! The owned Pi extension (`src/pi_status.js`) driven by `pi_status_harness.mjs` with a fake
//! Pi package and a fake hook client. Skipped (with a note) where `node` is not on `PATH`.

#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::process::Command;

#[test]
fn pi_status_extension_reports_session_and_writes_the_leaf() {
    if Command::new("node").arg("--version").output().is_err() {
        eprintln!("node not found: pi_status.js not exercised");
        return;
    }
    let t = tempfile::tempdir().unwrap();
    let pkg = t
        .path()
        .join("node_modules/@earendil-works/pi-coding-agent");
    fs::create_dir_all(&pkg).unwrap();
    fs::write(
        pkg.join("package.json"),
        r#"{"name":"@earendil-works/pi-coding-agent","type":"module","main":"index.js"}"#,
    )
    .unwrap();
    fs::write(pkg.join("index.js"), "export const VERSION = \"1.8.0\";\n").unwrap();
    fs::write(t.path().join("package.json"), r#"{"type":"module"}"#).unwrap();
    fs::write(
        t.path().join("pi_status.js"),
        include_str!("../src/pi_status.js"),
    )
    .unwrap();
    let log = t.path().join("argv.log");
    let exe = t.path().join("fake-event");
    fs::write(
        &exe,
        format!("#!/bin/sh\necho \"$*\" >> '{}'\nexit 0\n", log.display()),
    )
    .unwrap();
    fs::set_permissions(&exe, fs::Permissions::from_mode(0o755)).unwrap();
    // The real Pi package, when installed, for the two-writer case.
    let pi_pkg = Command::new("npm")
        .args(["root", "-g"])
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .map(|root| std::path::Path::new(&root).join("@earendil-works/pi-coding-agent"))
        .filter(|p| p.join("dist/index.js").is_file());
    let mut cmd = Command::new("node");
    cmd.arg(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/pi_status_harness.mjs"
    ))
    .arg(t.path())
    .arg(&log)
    .arg(&exe)
    .current_dir(t.path());
    if let Some(p) = &pi_pkg {
        cmd.arg(p);
    }
    let out = cmd.output().unwrap();
    eprintln!("{}", String::from_utf8_lossy(&out.stdout));
    assert!(
        out.status.success(),
        "harness failed:\n{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(String::from_utf8_lossy(&out.stdout).contains("pi_status harness: ok"));
}
