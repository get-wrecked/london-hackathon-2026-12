//! Warns when OpenH264 will be built without its x86 SIMD assembly:
//! `openh264-sys2` assembles it only if it finds `nasm` (the `NASM`
//! variable, else `PATH`), and falls back to plain C silently otherwise.

use std::env;
use std::process::Command;

fn main() {
    println!("cargo::rerun-if-changed=build.rs");
    println!("cargo::rerun-if-env-changed=NASM");
    println!("cargo::rerun-if-env-changed=PATH");
    println!("cargo::rerun-if-env-changed=OPENH264_NO_ASM");

    let arch = env::var("CARGO_CFG_TARGET_ARCH").unwrap_or_default();
    if !matches!(arch.as_str(), "x86" | "x86_64") || env::var_os("OPENH264_NO_ASM").is_some() {
        return;
    }
    let nasm = env::var_os("NASM").unwrap_or_else(|| "nasm".into());
    let found = Command::new(&nasm)
        .arg("-v")
        .output()
        .is_ok_and(|o| o.status.success());
    if !found {
        println!(
            "cargo::warning=nasm not found: OpenH264 is built without its SIMD assembly, H.264 encoding runs plain C; install nasm or set NASM"
        );
    }
}
