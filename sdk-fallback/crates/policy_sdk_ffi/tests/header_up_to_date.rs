//! `include/policy_sdk.h` is generated from `src/` and checked in, so a
//! host can read it without building anything. This test keeps the two in
//! sync:
//! `POLICY_SDK_UPDATE_HEADER=1 cargo test -p policy_sdk_ffi header_up_to_date`
//! rewrites it, a plain run diffs it.

use std::path::Path;

fn generate(crate_dir: &Path) -> String {
    let config =
        cbindgen::Config::from_file(crate_dir.join("cbindgen.toml")).expect("cbindgen.toml");
    let bindings = cbindgen::Builder::new()
        .with_crate(crate_dir)
        .with_config(config)
        .generate()
        .expect("cbindgen generate");
    let mut out = Vec::new();
    bindings.write(&mut out);
    String::from_utf8(out).expect("utf-8 header")
}

fn normalize(s: &str) -> String {
    s.replace("\r\n", "\n").trim_end().to_string() + "\n"
}

#[test]
fn header_up_to_date() {
    let crate_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let header_path = crate_dir.join("include/policy_sdk.h");
    let generated = normalize(&generate(crate_dir));
    if std::env::var_os("POLICY_SDK_UPDATE_HEADER").is_some() {
        std::fs::write(&header_path, &generated).expect("write header");
        return;
    }
    let checked_in = normalize(&std::fs::read_to_string(&header_path).unwrap_or_default());
    assert_eq!(
        checked_in, generated,
        "include/policy_sdk.h is out of date; run POLICY_SDK_UPDATE_HEADER=1 cargo test -p policy_sdk_ffi header_up_to_date"
    );
}
