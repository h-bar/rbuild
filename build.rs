fn main() {
    // TARGET describes the executable being built, including when rbuild itself
    // is cross-compiled. HOST would describe the machine building it instead.
    let target = std::env::var("TARGET").expect("Cargo supplies TARGET");
    println!("cargo:rustc-env=RBUILD_TARGET={target}");
    println!("cargo:rerun-if-changed=build.rs");
}
