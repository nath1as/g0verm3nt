fn main() {
    let dir = std::env::var("CACTUS_ENGINE_DIR").unwrap_or_else(|_| "../vendor/engine".into());
    let abs = std::fs::canonicalize(&dir).expect("engine dir");
    println!("cargo:rustc-link-search=native={}", abs.display());
    println!("cargo:rustc-link-lib=static=cactus");
    println!("cargo:rustc-link-lib=dylib=c++");
    println!("cargo:rustc-link-lib=dylib=m");
    println!("cargo:rustc-link-lib=dylib=pthread");
    println!("cargo:rustc-link-lib=dylib=dl");
    println!("cargo:rerun-if-env-changed=CACTUS_ENGINE_DIR");
}
