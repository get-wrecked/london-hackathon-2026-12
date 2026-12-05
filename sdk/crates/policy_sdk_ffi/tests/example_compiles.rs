//! `examples/synthetic.c` is checked against the header: it must compile
//! with a C11 compiler, with the header as the only thing it needs besides
//! libc. Skipped where `cc` is not on the path.

use std::path::Path;
use std::process::Command;

#[test]
fn the_synthetic_client_compiles_against_the_header() {
    let crate_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let out = Path::new(env!("CARGO_TARGET_TMPDIR")).join("synthetic.o");
    let compile = Command::new("cc")
        .args(["-std=c11", "-Wall", "-Wextra", "-Werror", "-c", "-I"])
        .arg(crate_dir.join("include"))
        .arg(crate_dir.join("examples/synthetic.c"))
        .arg("-o")
        .arg(&out)
        .output();
    let output = match compile {
        Ok(output) => output,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            eprintln!("no cc on the path; skipping");
            return;
        }
        Err(e) => panic!("running cc: {e}"),
    };
    let _ = std::fs::remove_file(&out);
    assert!(
        output.status.success(),
        "synthetic.c does not compile:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
}
