//! Embeds the application icon into `folio.exe`.

use std::{env, fs, path::PathBuf, process::Command};

const ICON: &str = "assets/ferrule-open-fit.ico";

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed={ICON}");
    println!("cargo:rerun-if-env-changed=WINDRES");
    if env::var_os("CARGO_CFG_WINDOWS").is_none() {
        return;
    }
    let out = PathBuf::from(env::var_os("OUT_DIR").expect("OUT_DIR"));
    let script = out.join("folio.rc");
    let object = out.join("folio-res.o");
    // GPUI gives its windows the icon with resource ID 1; `tray.rs` loads the same one.
    fs::write(&script, format!("1 ICON \"{ICON}\"\n")).expect("write resource script");
    let windres = env::var_os("WINDRES").unwrap_or_else(|| "windres".into());
    let status = Command::new(windres)
        .args(["-O", "coff", "-I", "."])
        .arg("-i")
        .arg(&script)
        .arg("-o")
        .arg(&object)
        .status()
        .expect("run windres (part of the MinGW-w64 toolchain)");
    assert!(status.success(), "windres failed: {status}");
    println!("cargo:rustc-link-arg-bins={}", object.display());
}
