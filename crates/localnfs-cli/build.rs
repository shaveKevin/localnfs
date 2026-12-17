use std::{env, fs, path::PathBuf};

fn main() {
    // Apple's linker only signs arm64 by default. Sign both slices before lipo.
    println!("cargo:rustc-link-arg-bin=localnfs=-Wl,-adhoc_codesign");
    // Keep paths relocatable both in the app and beside the privileged helper.
    for path in ["@executable_path/lib", "@executable_path/../../Frameworks"] {
        println!("cargo:rustc-link-arg=-Wl,-rpath,{path}");
    }
    let lib = "libntfs-3g.91.dylib";
    let input = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../vendor/ntfs-3g/lib")
        .join(lib);
    println!("cargo:rerun-if-changed={}", input.display());
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    let profile = out
        .ancestors()
        .find(|p| p.ends_with("build"))
        .and_then(|p| p.parent())
        .expect("cargo profile directory");
    // Cargo runs test executables under a separate hashed directory.
    println!(
        "cargo:rustc-link-search=native={}",
        profile.join("lib").display()
    );
    {
        let dir = profile.join("lib");
        fs::create_dir_all(&dir).unwrap();
        let dest = dir.join(lib);
        // Never truncate a library mapped into an already running process.
        let tmp = dir.join(format!(".{lib}.{}", std::process::id()));
        fs::copy(&input, &tmp).expect("run scripts/build-ntfs.sh first");
        fs::rename(tmp, dest).unwrap();
    }
}
