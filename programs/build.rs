fn main() {
    // The OS's program layout (one segment per permission set).
    let dir = std::env::var("CARGO_MANIFEST_DIR").unwrap();
    let arch = std::env::var("CARGO_CFG_TARGET_ARCH").unwrap();
    println!("cargo:rustc-link-arg-bins=-T{dir}/../../userspace/linker/{arch}.ld");
    println!("cargo:rerun-if-changed=../../userspace/linker");
}
