fn main() {
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos") {
        println!("cargo:rerun-if-changed=src/running_image_macos.c");
        cc::Build::new()
            .file("src/running_image_macos.c")
            .compile("running_image");
    }
}
