fn main() {
    println!("cargo:rustc-check-cfg=cfg(devworks_bundled_managed_worker)");
    println!("cargo:rerun-if-env-changed=DEVWORKS_BUNDLED_MANAGED_WORKER");
    println!("cargo:rerun-if-env-changed=DEVWORKS_RELEASE_BUILD");
    if std::env::var("TARGET").as_deref() == Ok("x86_64-unknown-linux-gnu") {
        let path = std::env::var_os("DEVWORKS_BUNDLED_MANAGED_WORKER");
        assert!(
            std::env::var_os("DEVWORKS_RELEASE_BUILD").is_none() || path.is_some(),
            "Build and embed devworks-trial-worker before building a Linux x86-64 release."
        );
        if let Some(path) = path {
            let path = std::path::PathBuf::from(path);
            assert!(
                path.is_absolute() && path.is_file(),
                "Set DEVWORKS_BUNDLED_MANAGED_WORKER to the absolute path to the compiled worker."
            );
            println!("cargo:rerun-if-changed={}", path.display());
            println!(
                "cargo:rustc-env=DEVWORKS_BUNDLED_MANAGED_WORKER={}",
                path.display()
            );
            println!("cargo:rustc-cfg=devworks_bundled_managed_worker");
        }
    }
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos") {
        println!("cargo:rerun-if-changed=src/running_image_macos.c");
        cc::Build::new()
            .file("src/running_image_macos.c")
            .compile("running_image");
    }
}
