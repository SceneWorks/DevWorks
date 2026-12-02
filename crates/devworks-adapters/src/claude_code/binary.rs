//! Privately stage the exact macOS arm64 build covered by the signed release manifest.
use super::ClaudeError;
use sha2::{Digest, Sha256};
use std::fs::{File, Permissions};
use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use tempfile::TempDir;

/// Keep this value in the native host for the lifetime of its child. The host must keep the
/// staged directory outside the roots the child may write. An updater can replace the original
/// installation without changing the bytes used by status, initialization or resume.
pub struct PinnedClaudeBinary {
    _stage: TempDir,
    binary: PathBuf,
}

impl PinnedClaudeBinary {
    pub fn stage(source: &Path, private_parent: &Path) -> Result<Self, ClaudeError> {
        const SIZE: u64 = 312_806_400;
        const SHA256: &str = "09f153b46b5df9e8b3454716d682a91901de020cbca630f61dec1a015b32b5e9";
        if !source.is_file() {
            return Err(ClaudeError::Unavailable);
        }
        let input = File::open(source).map_err(|_| ClaudeError::Unavailable)?;
        if input
            .metadata()
            .map_err(|_| ClaudeError::Unavailable)?
            .len()
            != SIZE
        {
            return Err(ClaudeError::Unavailable);
        }
        let directory = tempfile::Builder::new()
            .prefix("claude-")
            .tempdir_in(private_parent)
            .map_err(|_| ClaudeError::Unavailable)?;
        let binary = directory.path().join("claude");
        let mut output = File::create_new(&binary).map_err(|_| ClaudeError::Unavailable)?;
        let mut input = input.take(SIZE + 1);
        let mut digest = Sha256::new();
        let mut buffer = vec![0u8; 128 * 1024];
        loop {
            let n = input
                .read(&mut buffer)
                .map_err(|_| ClaudeError::Unavailable)?;
            if n == 0 {
                break;
            }
            output
                .write_all(&buffer[..n])
                .map_err(|_| ClaudeError::Unavailable)?;
            digest.update(&buffer[..n]);
        }
        let hex: String = digest
            .finalize()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        if hex != SHA256 {
            return Err(ClaudeError::Unavailable);
        }
        output
            .set_permissions(Permissions::from_mode(0o500))
            .map_err(|_| ClaudeError::Unavailable)?;
        Ok(Self {
            _stage: directory,
            binary,
        })
    }

    pub fn path(&self) -> &Path {
        &self.binary
    }
}
