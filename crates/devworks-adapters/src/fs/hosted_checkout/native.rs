//! Descriptor-relative file operations for hosted checkouts on macOS and Linux.
use super::{CheckoutError, HostedCheckout, MAX_CHECKOUT_FILE_BYTES};
use crate::fs::{NativeFilesystem, client_staging, identity_for_file, unix};
use devworks_core::authority::destructive::FileIdentity;
use devworks_core::authority::reads::{ReadRefusal, ReadRequest, VerifiedReader};
use std::ffi::{CStr, CString};
use std::fs::{File, Permissions};
use std::io::{self, Write};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

const STAGING_PREFIX: &str = ".devworks-hosted-";

impl HostedCheckout {
    pub fn read(&self, relative: &str) -> Result<Vec<u8>, CheckoutError> {
        let (parents, name) = file_components(relative)?;
        let name = CString::new(name).map_err(|_| CheckoutError::OutsideScope)?;
        let parent = self.open_parent(parents)?;
        let before = inspect_target(parent.as_raw_fd(), &name)?
            .ok_or(CheckoutError::Read(ReadRefusal::NotFound))?;
        let bytes = NativeFilesystem::default()
            .read(&ReadRequest {
                root: &self.root,
                relative,
                max_bytes: MAX_CHECKOUT_FILE_BYTES as u64,
                allow_hard_links: false,
            })
            .map_err(|reason| match reason {
                ReadRefusal::TooLarge { .. } => CheckoutError::TooLarge,
                other => CheckoutError::Read(other),
            })?;
        if bytes.identity != Some(before.identity)
            || !self.same_parent(parents, &parent)?
            || inspect_target(parent.as_raw_fd(), &name)? != Some(before)
        {
            return Err(CheckoutError::OutsideScope);
        }
        Ok(bytes.bytes)
    }

    pub fn write_checked(
        &self,
        relative: &str,
        bytes: &[u8],
        before_publish: impl FnOnce() -> bool,
    ) -> Result<(), CheckoutError> {
        if bytes.len() > MAX_CHECKOUT_FILE_BYTES {
            return Err(CheckoutError::TooLarge);
        }
        let (parents, name) = file_components(relative)?;
        let name = CString::new(name).map_err(|_| CheckoutError::OutsideScope)?;
        let parent = self.open_parent(parents)?;
        let dir = parent.as_raw_fd();
        let before = inspect_target(dir, &name)?;
        let mut staged = StagedFile::create(&parent, &self.root.location)?;
        staged
            .file
            .write_all(bytes)
            .map_err(|_| CheckoutError::Unavailable)?;
        if let Some(target) = &before {
            staged
                .file
                .set_permissions(Permissions::from_mode(target.mode & 0o777))
                .map_err(|_| CheckoutError::Unavailable)?;
        }
        staged
            .file
            .sync_all()
            .map_err(|_| CheckoutError::Unavailable)?;

        // The guard may wait for the durable owner. Only use the held descriptor if the
        // checkout still names the same directory and entries after the guard returns.
        if !before_publish()
            || !self.same_parent(parents, &parent)?
            || inspect_target(dir, &name)? != before
            || inspect_target(dir, &staged.name)?.map(|entry| entry.identity)
                != Some(staged.identity)
        {
            return Err(CheckoutError::OutsideScope);
        }

        publish(dir, &staged.name, &name, before.is_some())?;
        if !self
            .same_parent(parents, &parent)
            .map_err(|_| CheckoutError::Uncertain)?
            || inspect_target(dir, &name)
                .map_err(|_| CheckoutError::Uncertain)?
                .map(|entry| entry.identity)
                != Some(staged.identity)
        {
            return Err(CheckoutError::Uncertain);
        }
        if let Some(before) = before {
            let displaced = inspect_target(dir, &staged.name)
                .map_err(|_| CheckoutError::Uncertain)?
                .ok_or(CheckoutError::Uncertain)?;
            // An atomic swap preserves the displaced file even if another writer changed
            // it just after the final preflight. Only remove it when it matches the witness.
            if !before.same_contents(&displaced) {
                return Err(CheckoutError::Uncertain);
            }
            unix::unlink_at(dir, &staged.name, false).map_err(|_| CheckoutError::Uncertain)?;
        }
        parent.sync_all().map_err(|_| CheckoutError::Uncertain)?;
        Ok(())
    }

    fn open_parent(&self, parents: &str) -> Result<File, CheckoutError> {
        if !self.root.location.is_absolute() {
            return Err(CheckoutError::OutsideScope);
        }
        let root_identity = self.root.identity.ok_or(CheckoutError::OutsideScope)?;
        let mut dir = unix::open_dir_nofollow(&self.root.location)
            .map_err(|_| CheckoutError::OutsideScope)?;
        let opened = unix::fstat(dir.as_raw_fd()).map_err(|_| CheckoutError::Unavailable)?;
        if unix::ident(&opened) != root_identity {
            return Err(CheckoutError::OutsideScope);
        }
        for part in parents.split_terminator('/') {
            let part = CString::new(part).map_err(|_| CheckoutError::OutsideScope)?;
            dir = unix::open_at(
                dir.as_raw_fd(),
                &part,
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW,
            )
            .map_err(|_| CheckoutError::OutsideScope)?;
            let opened = unix::fstat(dir.as_raw_fd()).map_err(|_| CheckoutError::Unavailable)?;
            if unix::ident(&opened).volume != root_identity.volume {
                return Err(CheckoutError::OutsideScope);
            }
        }
        Ok(File::from(dir))
    }

    fn same_parent(&self, parents: &str, held: &File) -> Result<bool, CheckoutError> {
        let now = self.open_parent(parents)?;
        Ok(identity_for_file(&now)
            .zip(identity_for_file(held))
            .is_some_and(|(now, held)| now == held))
    }
}

fn file_components(relative: &str) -> Result<(&str, &str), CheckoutError> {
    if relative.len() > 4096
        || relative.split('/').enumerate().any(|(index, part)| {
            let lower = part.to_ascii_lowercase();
            index >= 128
                || matches!(
                    lower.as_str(),
                    "" | "."
                        | ".."
                        | ".git"
                        | ".claude"
                        | ".claude.json"
                        | ".anthropic"
                        | ".credentials.json"
                        | ".ssh"
                        | ".aws"
                        | ".env"
                        | "keychains"
                )
                || part.contains(['\\', ':'])
                || part.chars().any(char::is_control)
                || lower.starts_with(".env.")
                || lower.starts_with(STAGING_PREFIX)
                || lower.ends_with(".keychain")
                || lower.ends_with(".keychain-db")
        })
    {
        return Err(CheckoutError::OutsideScope);
    }
    Ok(relative.rsplit_once('/').unwrap_or(("", relative)))
}

#[derive(Debug, PartialEq, Eq)]
struct Entry {
    identity: FileIdentity,
    mode: u32,
    size: i64,
    modified: (i64, libc::c_long),
    changed: (i64, libc::c_long),
}

impl Entry {
    fn same_contents(&self, other: &Self) -> bool {
        self.identity == other.identity
            && self.mode == other.mode
            && self.size == other.size
            && self.modified == other.modified
    }
}

// Darwin's mode_t is narrower than the mode expected by PermissionsExt.
#[allow(clippy::unnecessary_cast)]
fn inspect_target(dir: RawFd, name: &CStr) -> Result<Option<Entry>, CheckoutError> {
    match unix::stat_at(dir, name) {
        Ok(entry) => {
            let parent = unix::fstat(dir).map_err(|_| CheckoutError::Unavailable)?;
            if !unix::is_reg(&entry) || entry.st_nlink != 1 || entry.st_dev != parent.st_dev {
                return Err(CheckoutError::OutsideScope);
            }
            Ok(Some(Entry {
                identity: unix::ident(&entry),
                mode: entry.st_mode as u32,
                size: entry.st_size,
                modified: (entry.st_mtime, entry.st_mtime_nsec),
                changed: (entry.st_ctime, entry.st_ctime_nsec),
            }))
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(_) => Err(CheckoutError::Unavailable),
    }
}

struct StagedFile<'a> {
    parent: &'a File,
    name: CString,
    file: File,
    identity: FileIdentity,
}

impl<'a> StagedFile<'a> {
    fn create(parent: &'a File, root: &Path) -> Result<Self, CheckoutError> {
        let mut random = [0; 16];
        getrandom::fill(&mut random).map_err(|_| CheckoutError::Unavailable)?;
        let name = format!("{STAGING_PREFIX}{:032x}", u128::from_be_bytes(random));
        let file =
            client_staging::create(parent, root, &name).map_err(|_| CheckoutError::Unavailable)?;
        let identity = identity_for_file(&file).ok_or(CheckoutError::Uncertain)?;
        let name = CString::new(name).map_err(|_| CheckoutError::Unavailable)?;
        Ok(Self {
            parent,
            name,
            file,
            identity,
        })
    }
}

impl Drop for StagedFile<'_> {
    fn drop(&mut self) {
        let dir = self.parent.as_raw_fd();
        if unix::stat_at(dir, &self.name).is_ok_and(|entry| unix::ident(&entry) == self.identity) {
            let _ = unix::unlink_at(dir, &self.name, false);
        }
    }
}

fn publish(dir: RawFd, from: &CStr, to: &CStr, replace: bool) -> Result<(), CheckoutError> {
    #[cfg(target_os = "macos")]
    let flags = if replace {
        libc::RENAME_SWAP
    } else {
        libc::RENAME_EXCL
    };
    #[cfg(target_os = "linux")]
    let flags = if replace {
        libc::RENAME_EXCHANGE
    } else {
        libc::RENAME_NOREPLACE
    };
    // SAFETY: the descriptor remains open and both names are single NUL-terminated components.
    #[cfg(target_os = "macos")]
    let result = unsafe { libc::renameatx_np(dir, from.as_ptr(), dir, to.as_ptr(), flags) };
    // SAFETY: the descriptor remains open and both names are single NUL-terminated components.
    #[cfg(target_os = "linux")]
    let result = unsafe { libc::renameat2(dir, from.as_ptr(), dir, to.as_ptr(), flags) };
    if result == 0 {
        return Ok(());
    }
    if !replace && io::Error::last_os_error().kind() == io::ErrorKind::AlreadyExists {
        return Err(CheckoutError::OutsideScope);
    }
    Err(CheckoutError::Uncertain)
}

#[cfg(test)]
mod tests {
    use super::*;
    use devworks_core::authority::reads::ReadRoot;
    use std::fs;
    use std::os::unix::fs::symlink;

    fn checkout(root: &Path) -> HostedCheckout {
        HostedCheckout::new(ReadRoot {
            location: root.to_path_buf(),
            identity: identity_for_file(&File::open(root).unwrap()),
        })
    }

    #[test]
    fn reads_and_atomically_replaces_only_bounded_regular_checkout_files() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        fs::create_dir(root.join("src")).unwrap();
        let scope = checkout(&root);
        scope.write("root-note", b"root").unwrap();
        assert_eq!(scope.read("root-note").unwrap(), b"root");
        scope.write("src/example", b"first").unwrap();
        assert_eq!(scope.read("src/example").unwrap(), b"first");
        let target = root.join("src/example");
        fs::set_permissions(&target, Permissions::from_mode(0o750)).unwrap();
        let old = File::open(&target).unwrap();
        scope.write("src/example", b"second").unwrap();
        assert_eq!(scope.read("src/example").unwrap(), b"second");
        assert_ne!(
            identity_for_file(&old),
            identity_for_file(&File::open(&target).unwrap())
        );
        assert_eq!(
            target.metadata().unwrap().permissions().mode() & 0o777,
            0o750
        );
        assert_eq!(
            scope.write("src/example", &vec![b'x'; MAX_CHECKOUT_FILE_BYTES + 1]),
            Err(CheckoutError::TooLarge)
        );
        assert_eq!(fs::read(&target).unwrap(), b"second");
        fs::write(
            root.join("too-large"),
            vec![b'x'; MAX_CHECKOUT_FILE_BYTES + 1],
        )
        .unwrap();
        assert_eq!(scope.read("too-large"), Err(CheckoutError::TooLarge));
        assert_eq!(fs::read_dir(root.join("src")).unwrap().count(), 1);
    }

    #[test]
    fn refuses_paths_that_could_name_metadata_credentials_or_another_tree() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let scope = checkout(&root);
        for relative in [
            "",
            "../sentinel",
            "/outside",
            "src/./file",
            "src//file",
            "src\\file",
            ".GiT/config",
            ".claude.json",
            ".credentials.json",
            "Library/Keychains/test",
            "credentials/login.keychain-db",
            ".env",
            "dir/.Env.local",
        ] {
            assert_eq!(
                scope.read(relative),
                Err(CheckoutError::OutsideScope),
                "{relative}"
            );
            assert_eq!(
                scope.write(relative, b"other"),
                Err(CheckoutError::OutsideScope),
                "{relative}"
            );
        }
        assert!(fs::read_dir(&root).unwrap().next().is_none());
    }

    #[test]
    fn refuses_final_and_parent_symlinks_and_hardlinked_files() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().canonicalize().unwrap();
        let root = base.join("checkout");
        let outside = base.join("outside");
        fs::create_dir(&root).unwrap();
        fs::create_dir(&outside).unwrap();
        let sentinel = outside.join("sentinel");
        fs::write(&sentinel, b"untouched").unwrap();
        symlink(&outside, root.join("directory")).unwrap();
        symlink(&sentinel, root.join("file")).unwrap();
        fs::hard_link(&sentinel, root.join("hard")).unwrap();
        let scope = checkout(&root);
        for relative in ["directory/sentinel", "directory/new", "file", "hard"] {
            assert_eq!(
                scope.read(relative),
                Err(CheckoutError::OutsideScope),
                "{relative}"
            );
            assert_eq!(
                scope.write(relative, b"other"),
                Err(CheckoutError::OutsideScope),
                "{relative}"
            );
        }
        assert_eq!(fs::read(&sentinel).unwrap(), b"untouched");
        assert!(!outside.join("new").exists());
    }

    #[test]
    fn refuses_a_replaced_checkout_root_even_when_it_contains_the_same_filename() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().canonicalize().unwrap();
        let root = base.join("checkout");
        fs::create_dir(&root).unwrap();
        fs::write(root.join("safe"), b"first").unwrap();
        let scope = checkout(&root);
        let moved = base.join("previous");
        fs::rename(&root, &moved).unwrap();
        fs::create_dir(&root).unwrap();
        fs::write(root.join("safe"), b"replacement").unwrap();
        assert_eq!(scope.read("safe"), Err(CheckoutError::OutsideScope));
        assert_eq!(
            scope.write("safe", b"other"),
            Err(CheckoutError::OutsideScope)
        );
        assert_eq!(fs::read(root.join("safe")).unwrap(), b"replacement");
        fs::remove_file(root.join("safe")).unwrap();
        fs::remove_dir(&root).unwrap();
        symlink(&moved, &root).unwrap();
        assert_eq!(scope.read("safe"), Err(CheckoutError::OutsideScope));
        assert_eq!(
            scope.write("safe", b"other"),
            Err(CheckoutError::OutsideScope)
        );
        assert_eq!(fs::read(moved.join("safe")).unwrap(), b"first");
    }

    #[test]
    fn creating_a_file_cannot_replace_an_entry_that_appeared_before_publication() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = File::open(tmp.path()).unwrap();
        fs::write(tmp.path().join("staged"), b"first").unwrap();
        fs::write(tmp.path().join("target"), b"other").unwrap();
        assert_eq!(
            publish(dir.as_raw_fd(), c"staged", c"target", false),
            Err(CheckoutError::OutsideScope)
        );
        assert_eq!(fs::read(tmp.path().join("target")).unwrap(), b"other");
    }

    #[test]
    fn a_revoked_guard_cannot_publish_a_staged_file() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let scope = checkout(&root);
        fs::write(root.join("target"), b"original").unwrap();
        for relative in ["target", "new"] {
            assert_eq!(
                scope.write_checked(relative, b"changed", || false),
                Err(CheckoutError::OutsideScope),
            );
        }
        assert_eq!(fs::read(root.join("target")).unwrap(), b"original");
        assert_eq!(fs::read_dir(&root).unwrap().count(), 1);
    }

    #[test]
    fn refuses_publication_when_a_parent_moves_outside_during_the_guard() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().canonicalize().unwrap();
        let root = base.join("checkout");
        let parent = root.join("nested");
        let outside = base.join("outside");
        fs::create_dir_all(&parent).unwrap();
        fs::write(parent.join("target"), b"original").unwrap();
        let scope = checkout(&root);
        assert_eq!(
            scope.write_checked("nested/target", b"changed", || {
                fs::rename(&parent, &outside).unwrap();
                true
            }),
            Err(CheckoutError::OutsideScope),
        );
        assert_eq!(fs::read(outside.join("target")).unwrap(), b"original");
        assert_eq!(fs::read_dir(&outside).unwrap().count(), 1);
    }

    #[test]
    fn replacing_an_entry_preserves_a_concurrent_writers_data_for_reconciliation() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = File::open(tmp.path()).unwrap();
        fs::write(tmp.path().join("staged"), b"new").unwrap();
        let target = tmp.path().join("target");
        fs::write(&target, b"expected").unwrap();
        let before = inspect_target(dir.as_raw_fd(), c"target").unwrap().unwrap();
        fs::write(target, b"concurrent edit").unwrap();
        publish(dir.as_raw_fd(), c"staged", c"target", true).unwrap();
        let displaced = inspect_target(dir.as_raw_fd(), c"staged").unwrap().unwrap();
        assert!(!before.same_contents(&displaced));
        assert_eq!(
            fs::read(tmp.path().join("staged")).unwrap(),
            b"concurrent edit"
        );
    }
}
