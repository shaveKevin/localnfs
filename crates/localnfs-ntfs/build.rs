use std::{env, path::PathBuf, process::Command};

fn main() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../vendor/ntfs-3g");
    let headers = root.join("include/ntfs-3g");
    let config = root.join("source");
    let lib = root.join("lib");
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    println!("cargo:rerun-if-changed=src/bridge.c");
    println!("cargo:rerun-if-changed={}", headers.display());
    println!(
        "cargo:rerun-if-changed={}",
        config.join("config.h").display()
    );
    println!("cargo:rerun-if-changed={}", lib.display());
    let object = out.join("bridge.o");
    let status = Command::new("xcrun")
        .args([
            "--sdk",
            "macosx",
            "clang",
            "-std=gnu11",
            "-DHAVE_CONFIG_H",
            "-fno-strict-aliasing",
            "-O2",
            "-Wall",
            "-Wextra",
            "-mmacosx-version-min=13.0",
        ])
        .arg("-I")
        .arg(headers)
        .arg("-I")
        .arg(config)
        .args(["-c", "src/bridge.c", "-o"])
        .arg(&object)
        .status()
        .expect("Apple Command Line Tools are required");
    assert!(status.success(), "failed to compile NTFS bridge");
    assert!(Command::new("ar")
        .arg("rcs")
        .arg(out.join("librnbridge.a"))
        .arg(object)
        .status()
        .unwrap()
        .success());
    println!("cargo:rustc-link-search=native={}", out.display());
    println!("cargo:rustc-link-lib=static=rnbridge");
    println!("cargo:rustc-link-search=native={}", lib.display());
    println!("cargo:rustc-link-lib=dylib=ntfs-3g");
    println!("cargo:rustc-link-arg=-Wl,-rpath,{}", lib.display());
}
