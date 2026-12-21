use std::{env, fs, path::PathBuf};

const GHOSTTY_REV: &str = "58deb5fb92503433c9da25047f9e7932b0ef1a2c";

fn main() {
    xshell_buildinfo::emit();
    if env::var_os("CARGO_FEATURE_GHOSTTY_VT").is_none() {
        return;
    }
    let target = env::var("TARGET").unwrap();
    println!("cargo:rerun-if-env-changed=XSHELL_GHOSTTY_PREFIX");
    let prefix = env::var_os("XSHELL_GHOSTTY_PREFIX")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            env::home_dir()
                .expect("no home; set XSHELL_GHOSTTY_PREFIX")
                .join(".cache/xshell/libghostty-vt")
                .join(GHOSTTY_REV)
                .join(&target)
        });
    let receipt = fs::read_to_string(prefix.join("xshell-target")).unwrap_or_default();
    assert_eq!(receipt.trim(), format!("{GHOSTTY_REV} {target}"),
        "Missing or wrong libghostty-vt in {}. Run scripts/terminal-state/prepare.sh {target} from the checkout root.", prefix.display());
    println!("cargo:rerun-if-changed={}", prefix.display());
    println!("cargo:rerun-if-changed=src/server/terminal_state.c");
    cc::Build::new()
        .define("GHOSTTY_STATIC", None)
        .include(prefix.join("include"))
        .file("src/server/terminal_state.c")
        .compile("xshell_terminal_state");
    println!(
        "cargo:rustc-link-search=native={}",
        prefix.join("lib").display()
    );
    if target.contains("windows") {
        println!("cargo:rustc-link-lib=static:+verbatim=ghostty-vt-static.lib");
        println!("cargo:rustc-link-lib=ntdll");
    } else {
        println!("cargo:rustc-link-lib=static=ghostty-vt");
    }
}
