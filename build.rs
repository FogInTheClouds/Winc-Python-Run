use std::{env, path::PathBuf, process::Command};

fn main() {
    // Windows requires an OS compatibility manifest for layered child HWNDs.
    println!("cargo:rerun-if-changed=src/app.manifest");
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    if env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
        println!("cargo:rustc-link-arg=/MANIFEST:EMBED");
        println!("cargo:rustc-link-arg=/MANIFESTINPUT:src/app.manifest");
    } else {
        let dir = PathBuf::from(env::var_os("OUT_DIR").unwrap());
        let rc = dir.join("app.rc");
        let obj = dir.join("app.o");
        std::fs::write(&rc, "1 24 \"src/app.manifest\"\n").unwrap();
        let status = Command::new("windres")
            .arg(&rc)
            .args(["-O", "coff", "-o"])
            .arg(&obj)
            .status()
            .expect("MinGW windres is required to embed the Windows manifest");
        assert!(status.success(), "failed to embed the Windows manifest");
        println!("cargo:rustc-link-arg={}", obj.display());
    }
}
