use std::{env, path::PathBuf};

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=memory.x");

    // `--nmagic`: don't page-align .text (standard for bare-metal Cortex-M).
    // `-Tlink.x`: the script cortex-m-rt generates in its OUT_DIR (it is added to the
    // linker search path by cortex-m-rt's own build.rs). It contains the full section
    // layout plus `INCLUDE memory.x` for the board-specific memory map.
    println!("cargo:rustc-link-arg-bins=--nmagic");
    println!("cargo:rustc-link-arg-bins=-Tlink.x");

    // defmt 1.x generates its own defmt.x (PROVIDE(_defmt_panic), PROVIDE(_defmt_timestamp),
    // EXTERN(_defmt_acquire/_release)) and puts its OUT_DIR on the linker search path —
    // billy5's build.rs passes the same flag.
    println!("cargo:rustc-link-arg-bins=-Tdefmt.x");

    // Resolve that `INCLUDE`: put this crate's directory on the linker search path so
    // `memory.x` (our 32K boot-region layout) is found, regardless of the build CWD.
    let manifest = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").unwrap());
    println!("cargo:rustc-link-search=native={}", manifest.display());
}
