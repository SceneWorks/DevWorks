//! Privately stage the exact macOS arm64 build covered by the signed release manifest.
use super::ClaudeError;
use sha2::{Digest, Sha256};
use std::fs::{File, Permissions};
use std::io::{Read, Write};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use tempfile::TempDir;

/// Keep this value in the native host for the lifetime of its child. The host must keep the
/// staged directory outside the roots the child may write. An updater can replace the original
/// installation without changing the bytes used by status, initialization or resume.
pub struct PinnedClaudeBinary {
    _stage: Option<TempDir>,
    binary: PathBuf,
}

const SIZE: u64 = 410_002_496;
const SHA256: &str = "5ff7d132ea6b4c7bed79e6d51d617585a7e3dd24b69bec55904fbed685e47772";

impl PinnedClaudeBinary {
    pub fn stage(source: &Path, private_parent: &Path) -> Result<Self, ClaudeError> {
        let directory = tempfile::Builder::new()
            .prefix("claude-")
            .tempdir_in(private_parent)
            .map_err(|_| ClaudeError::Unavailable)?;
        let binary = directory.path().join("claude");
        copy_pinned(source, &binary).map_err(|_| ClaudeError::Unavailable)?;
        Ok(Self {
            _stage: Some(directory),
            binary,
        })
    }

    /// Reuse one verified private artifact across DevWorks launches. A fixed staging file and
    /// lock bound the storage left by an interrupted copy to a single partial artifact.
    pub fn cached(source: &Path, cache: &Path) -> Result<Self, ClaudeError> {
        let open = || -> std::io::Result<_> {
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(cache)?;
            let info = std::fs::symlink_metadata(cache)?;
            if !info.is_dir() || info.permissions().mode() & 0o077 != 0 {
                return Err(std::io::ErrorKind::PermissionDenied.into());
            }
            let lock = File::options()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(cache.join("stage.lock"))?;
            lock.lock()?;
            let binary = cache.join(SHA256);
            let pending = cache.join("pending");
            match std::fs::remove_file(&pending) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
            let valid = std::fs::symlink_metadata(&binary)
                .is_ok_and(|info| info.is_file() && info.permissions().mode() & 0o777 == 0o500)
                && verify(File::open(&binary)?, std::io::sink()).is_ok();
            if !valid {
                copy_pinned(source, &pending)?;
                std::fs::rename(&pending, &binary)?;
            }
            Ok(Self {
                _stage: None,
                binary,
            })
        };
        open().map_err(|_| ClaudeError::Unavailable)
    }

    pub fn path(&self) -> &Path {
        &self.binary
    }
}

fn copy_pinned(source: &Path, target: &Path) -> std::io::Result<()> {
    let input = File::open(source)?;
    if !input.metadata()?.is_file() {
        return Err(std::io::ErrorKind::InvalidData.into());
    }
    let mut output = File::create_new(target)?;
    verify(input, &mut output)?;
    output.set_permissions(Permissions::from_mode(0o500))?;
    output.sync_all()
}

fn verify(input: File, mut output: impl Write) -> std::io::Result<()> {
    if input.metadata()?.len() != SIZE {
        return Err(std::io::ErrorKind::InvalidData.into());
    }
    let mut input = input.take(SIZE + 1);
    let mut digest = Sha256::new();
    let mut buffer = vec![0u8; 128 * 1024];
    loop {
        let n = input.read(&mut buffer)?;
        if n == 0 {
            break;
        }
        output.write_all(&buffer[..n])?;
        digest.update(&buffer[..n]);
    }
    let hex: String = digest
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    if hex != SHA256 {
        return Err(std::io::ErrorKind::InvalidData.into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::MetadataExt;

    #[test]
    #[ignore = "needs the exact published Claude Code executable"]
    fn pinned_cache_reuses_its_verified_inode_and_removes_an_abandoned_partial_copy() {
        let source = std::env::var_os("DEVWORKS_TEST_CLAUDE_BINARY").unwrap();
        let root = tempfile::tempdir().unwrap();
        let cache = root.path().join("cache");
        let first = PinnedClaudeBinary::cached(Path::new(&source), &cache).unwrap();
        let identity = first.path().metadata().unwrap().ino();
        drop(first);
        let pending = cache.join("pending");
        std::fs::write(&pending, b"incomplete pinned copy").unwrap();
        let second = PinnedClaudeBinary::cached(&root.path().join("unused"), &cache).unwrap();
        assert_eq!(second.path().metadata().unwrap().ino(), identity);
        assert!(!pending.exists());
    }
}
