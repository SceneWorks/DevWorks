// Exercise DLL resolution and a visible window through the real CUDA qualification launcher.
use std::ffi::c_void;
use std::io;

#[link(name = "kernel32")]
unsafe extern "system" {
    fn LoadLibraryW(name: *const u16) -> *mut c_void;
}

#[link(name = "user32")]
unsafe extern "system" {
    fn MessageBoxW(window: isize, text: *const u16, title: *const u16, flags: u32) -> i32;
}

fn wide(value: &str) -> Vec<u16> {
    value.encode_utf16().chain([0]).collect()
}

fn main() -> io::Result<()> {
    for library in [
        "nvcuda.dll",
        "nvrtc64_120_0.dll",
        "curand64_10.dll",
        "cublas64_12.dll",
        "cublasLt64_12.dll",
        "cudart64_12.dll",
        "VCRUNTIME140.dll",
    ] {
        if unsafe { LoadLibraryW(wide(library).as_ptr()) }.is_null() {
            return Err(io::Error::other(format!(
                "cannot load {library}: {}",
                io::Error::last_os_error()
            )));
        }
    }
    eprintln!("probe: required native DLLs loaded");
    let text = wide("Close this window to finish the CUDA qualification launcher check.");
    let title = wide("DevWorks CUDA qualification probe");
    let result = unsafe { MessageBoxW(0, text.as_ptr(), title.as_ptr(), 1) };
    if result == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}
