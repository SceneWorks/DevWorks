//! Measure the kernel-selected executable object once before opening the production store.
//! An unsupported host or replaced/unreadable image leaves an explicit unknown in history.
use devworks_core::protocol::provider::Digest;

#[cfg(target_os = "macos")]
pub fn open_image() -> Option<std::fs::File> {
    use std::os::fd::FromRawFd;
    unsafe extern "C" {
        fn devworks_open_running_image() -> std::ffi::c_int;
    }
    // SAFETY: the helper takes no arguments and returns a new, owned descriptor or -1.
    let fd = unsafe { devworks_open_running_image() };
    (fd >= 0).then(|| unsafe { std::fs::File::from_raw_fd(fd) })
}

#[cfg(target_os = "linux")]
pub fn open_image() -> Option<std::fs::File> {
    std::fs::File::open("/proc/self/exe").ok() // dev-host: allow-path kernel reference to this process's mapped executable
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub fn open_image() -> Option<std::fs::File> {
    None
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
pub fn digest() -> Option<Digest> {
    use sha2::{Digest as _, Sha256};
    use std::os::unix::fs::MetadataExt;
    let mut file = open_image()?;
    let stat = |file: &std::fs::File| {
        file.metadata().ok().filter(|m| m.is_file()).map(|m| {
            (
                m.len(),
                m.mtime(),
                m.mtime_nsec(),
                m.ctime(),
                m.ctime_nsec(),
            )
        })
    };
    let before = stat(&file)?;
    use std::io::Read;
    let mut hash = Sha256::new();
    let mut count = 0_u64;
    let mut buffer = vec![0; 65536];
    while count < before.0 {
        let n = file.read(&mut buffer).ok()?;
        if n == 0 {
            return None;
        }
        hash.update(&buffer[..n]);
        count += n as u64;
    }
    if count != before.0 || stat(&file)? != before {
        return None;
    }
    hash.finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<String>()
        .try_into()
        .ok()
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub fn digest() -> Option<Digest> {
    None
}

#[cfg(all(test, any(target_os = "macos", target_os = "linux")))]
#[test]
fn measures_the_open_native_image() {
    use std::os::unix::fs::MetadataExt;
    let loaded = open_image()
        .expect("kernel-selected image")
        .metadata()
        .unwrap();
    let file = std::env::current_exe().unwrap().metadata().unwrap();
    assert_eq!((loaded.dev(), loaded.ino()), (file.dev(), file.ino()));
    assert!(digest().is_some());
}

#[cfg(all(test, not(any(target_os = "macos", target_os = "linux"))))]
#[test]
fn unsupported_kernel_image_is_explicitly_unknown() {
    assert!(open_image().is_none());
    assert!(digest().is_none());
}
