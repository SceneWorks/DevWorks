fn main() {
    if std::env::var("TARGET").as_deref() != Ok("x86_64-unknown-linux-gnu") {
        return;
    }
    let source = "src/build_trial/canary.c";
    println!("cargo:rerun-if-changed={source}");
    let path = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap()).join("trial-canary");
    let mut cc = cc::Build::new().get_compiler().to_command();
    let built = cc
        .args(["-static", "-Os", source, "-o"])
        .arg(&path)
        .status()
        .is_ok_and(|s| s.success());
    if !built {
        // The optional probe needs static libc on the build host. Other app functions
        // work on distributions that cannot supply it. They cannot qualify a trial.
        std::fs::write(path, []).expect("record unavailable build-trial probe");
    }
}
