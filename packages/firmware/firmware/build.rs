// Linker script chain:
//   --nmagic         no page-aligning of load segments (probe-rs friendly)
//   -Tlink.x         cortex-m-rt's template (INCLUDEs our memory.x at top)
//   -Tdefmt.x        defmt's symbol PROVIDEs (_defmt_panic, _defmt_timestamp, ...)
//   -Tfw_end.x       defines __fw_image_end; MUST come after link.x so .data is
//                    placed when the expression is evaluated
//   -L manifest dir  so `INCLUDE memory.x` and fw_end.x resolve to OUR files
fn main() {
    println!("cargo:rustc-link-arg-bins=--nmagic");
    println!("cargo:rustc-link-arg-bins=-Tlink.x");
    println!("cargo:rustc-link-arg-bins=-Tdefmt.x");
    println!("cargo:rustc-link-arg-bins=-Tfw_end.x");
    println!("cargo:rustc-link-search=native={}", std::env::var("CARGO_MANIFEST_DIR").unwrap());
}
