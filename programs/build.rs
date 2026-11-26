fn main() {
    // The OS's program layout, with thread-local storage (../linker).
    let dir = std::env::var("CARGO_MANIFEST_DIR").unwrap();
    let arch = std::env::var("CARGO_CFG_TARGET_ARCH").unwrap();
    println!("cargo:rustc-link-arg-bins=-T{dir}/../linker/{arch}.ld");
    println!("cargo:rerun-if-changed=../linker");
}
