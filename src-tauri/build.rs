mod daemon_asset;
// The own-Daemon check of a Windows Desktop (`daemon_asset::verify_own`).
mod windows_asset;

fn main() {
    // The build identity (Lesani/xshell#49): `XSHELL_BUILDINFO_STAMP`, see `src/build_id.rs`.
    xshell_buildinfo::emit();
    // The GitHub repo whose releases provide xshelld binaries (forks set their own).
    println!("cargo:rerun-if-env-changed=XSHELL_RELEASE_REPO");
    // Slice 5: a Desktop embeds only its own target's Daemon. The cross-embedded Daemons
    // (the musl one in Windows Desktops, the Windows one in Linux Desktops) are gone; saved
    // SSH routes download the signed release build.
    embedded_own_daemon();
    tauri_build::build()
}

/// The Desktop's own-target `xshelld` (ADR-0017): `XSHELL_DAEMON_ASSET` (a path) and
/// `XSHELL_DAEMON_SHA256`, both or neither. Linux, macOS and x86_64 Windows; checked by
/// `daemon_asset::verify_own` against this Desktop's build, so a release never carries the
/// wrong Daemon.
fn embedded_own_daemon() {
    use std::path::{Path, PathBuf};
    println!("cargo:rerun-if-env-changed=XSHELL_DAEMON_ASSET");
    println!("cargo:rerun-if-env-changed=XSHELL_DAEMON_SHA256");
    let path = std::env::var_os("XSHELL_DAEMON_ASSET");
    let hash = std::env::var("XSHELL_DAEMON_SHA256").ok();
    let out = PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
    let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let target_arch = std::env::var("CARGO_CFG_TARGET_ARCH").unwrap_or_default();
    let generated = match (path, hash) {
        (None, None) => "const EMBEDDED_OWN_DAEMON: Option<(&[u8], &str)> = None;".into(),
        (Some(path), Some(hash)) => {
            if !matches!(target_os.as_str(), "linux" | "macos")
                && !(target_os == "windows" && target_arch == "x86_64")
            {
                panic!("XSHELL_DAEMON_ASSET is for Linux, macOS and x86_64 Windows Desktops, not {target_os} {target_arch}");
            }
            let path = PathBuf::from(path)
                .canonicalize()
                .expect("own Daemon asset path");
            println!("cargo:rerun-if-changed={}", path.display());
            let stamp = xshell_buildinfo::resolve(Path::new(env!("CARGO_MANIFEST_DIR")), &|key| {
                std::env::var(key).ok()
            })
            .expect("Desktop source identity")
            .expect("an embedded Daemon requires a known source identity");
            let expected = xshell_protocol::build::BuildId {
                commit: stamp.commit,
                dirty: stamp.dirty,
                time: stamp.time,
            };
            let bytes = std::fs::read(&path).expect("read own Daemon asset");
            daemon_asset::verify_own(&bytes, &hash, &expected, &target_os, &target_arch)
                .expect("invalid embedded Daemon");
            std::fs::write(out.join("own-daemon.bin"), bytes).expect("copy own Daemon asset");
            format!("const EMBEDDED_OWN_DAEMON: Option<(&[u8], &str)> = Some((include_bytes!(concat!(env!(\"OUT_DIR\"), \"/own-daemon.bin\")), {hash:?}));")
        }
        _ => panic!("set both XSHELL_DAEMON_ASSET and XSHELL_DAEMON_SHA256, or neither"),
    };
    std::fs::write(out.join("own-daemon.rs"), generated).expect("write own Daemon include");
}
