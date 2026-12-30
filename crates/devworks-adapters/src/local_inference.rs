//! Official local snapshot metadata and the target-specific SceneWorks LLM runtime.

pub mod catalog;
pub mod snapshots;

#[cfg(all(
    feature = "local-inference",
    any(
        all(target_os = "macos", target_arch = "aarch64"),
        all(target_os = "windows", target_arch = "x86_64", target_env = "msvc"),
    )
))]
pub mod generation;

#[cfg(all(
    feature = "candidate-runtime",
    target_os = "macos",
    target_arch = "aarch64"
))]
pub use runtime_macos as runtime;

#[cfg(all(
    feature = "candidate-runtime",
    target_os = "windows",
    target_arch = "x86_64",
    target_env = "msvc"
))]
pub use runtime_cuda as runtime;

#[cfg(all(
    feature = "local-inference",
    any(
        all(target_os = "macos", target_arch = "aarch64"),
        all(target_os = "windows", target_arch = "x86_64", target_env = "msvc")
    )
))]
pub fn catalog_evidence() -> Option<serde_json::Value> {
    Some(match runtime::catalog() {
        Ok(catalog) => serde_json::json!({
            "nativePrerequisites": runtime::NATIVE_PREREQUISITES,
            "catalog": catalog.snapshot().to_json(),
        }),
        Err(error) => serde_json::json!({
            "nativePrerequisites": runtime::NATIVE_PREREQUISITES,
            "catalogError": error.to_string(),
        }),
    })
}

#[cfg(not(all(
    feature = "local-inference",
    any(
        all(target_os = "macos", target_arch = "aarch64"),
        all(target_os = "windows", target_arch = "x86_64", target_env = "msvc")
    )
)))]
pub fn catalog_evidence() -> Option<serde_json::Value> {
    None
}
