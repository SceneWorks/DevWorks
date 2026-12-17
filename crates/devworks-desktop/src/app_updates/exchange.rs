//! The ordinary installed entrypoint remains discoverable across every replacement.
use super::{
    Installation, Journal, create_private_dir, digest_executable, native_error, source,
    sync_directory,
};
use devworks_core::ports::storage::{Cancellation, FileDigest};
use devworks_core::ports::update::{InstallOwner, ReleaseFile};
use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::{Path, PathBuf};

pub(super) fn prepare(install: &Installation, journal: &Journal) -> Result<PathBuf, String> {
    let path = install.prepared_root(&journal.transaction);
    create_private_dir(&path).map_err(native_error)?;
    let result = source(&journal.profile)
        .materialize(&journal.approval.stage, &path, &Cancellation::default())
        .map_err(|error| error.message)
        .and_then(|()| platform_identity(install.owner, &path));
    if result.is_err() {
        let _ = std::fs::remove_dir_all(&path);
    }
    result?;
    sync_directory(&install.control)?;
    Ok(path)
}

pub(super) fn activate(
    install: &Installation,
    journal: &Journal,
    prepared: &Path,
) -> Result<(), String> {
    let manifest = &journal.approval.stage.manifest;
    if digest_executable(&install.canonical_entry()?)? != journal.old_digest
        || digest_executable(&prepared.join(install.owner.entrypoint()))?
            != manifest.entrypoint().content.sha256
    {
        return Err("The old or prepared application changed before replacement.".into());
    }
    if install.owner == InstallOwner::WindowsPerUser {
        let key = &journal.approval.stage.manifest_digest;
        let next = install.root.join("versions").join(key);
        // A rollback, or an interruption before the pointer moved, leaves an earlier attempt's
        // copy of this release inactive under its name. Reuse it only as the exact signed
        // inventory; otherwise keep its files and the active installation unchanged.
        let reuse = super::present(&next)?;
        if reuse && !matches_inventory(&next, &manifest.files)? {
            return Err(
                "An inactive copy of this release has unowned or changed files. Its files were kept."
                    .into(),
            );
        }
        if !reuse {
            move_new(prepared, &next).map_err(native_error)?;
        }
        install.replace_private(&install.root, "current", key.as_bytes())?;
        if reuse {
            remove_unused(install, journal);
        }
        Ok(())
    } else {
        swap(&install.root, prepared).map_err(native_error)?;
        sync_parents(&install.root, prepared)
    }
}

pub(super) fn rollback(install: &Installation, journal: &Journal) -> Result<(), String> {
    if digest_executable(&install.canonical_entry()?)?
        != journal.approval.stage.manifest.entrypoint().content.sha256
    {
        return Err("The installed candidate changed and cannot be rolled back safely.".into());
    }
    let prepared = install.prepared_root(&journal.transaction);
    if install.owner == InstallOwner::WindowsPerUser {
        let old_key = &journal.old_pointer;
        if !devworks_core::fingerprint::is_sha256_hex(old_key) {
            return Err("The previous Windows installation pointer is invalid.".into());
        }
        let previous = install.root.join("versions").join(old_key);
        verify_predecessor(install.owner, &previous, &journal.old_digest)?;
        install.replace_private(&install.root, "current", old_key.as_bytes())
    } else {
        verify_predecessor(install.owner, &prepared, &journal.old_digest)?;
        swap(&install.root, &prepared).map_err(native_error)?;
        sync_parents(&install.root, &prepared)
    }
}

/// The old normal address was verified. Retire only this transaction's prepared
/// candidate and only when its main executable still matches the signed stage.
pub(super) fn remove_unused(install: &Installation, journal: &Journal) {
    let prepared = install.prepared_root(&journal.transaction);
    let candidate = prepared.join(install.owner.entrypoint());
    if super::private_to_owner(&prepared, true).unwrap_or(false)
        && digest_executable(&candidate).is_ok_and(|actual| {
            actual == journal.approval.stage.manifest.entrypoint().content.sha256
        })
    {
        let _ = std::fs::remove_dir_all(&prepared);
        let _ = sync_directory(&install.control);
    }
}

/// Retires what the finished `journal` left before the update that installs `next` (a
/// manifest digest) starts.
pub(super) fn retire_previous(install: &Installation, journal: &Journal, next: &str) {
    if journal.stage != super::Stage::Healthy {
        remove_unused(install, journal);
        retire_inactive(install, journal, next);
        return;
    }
    let retired = match install.owner {
        InstallOwner::WindowsPerUser
            if devworks_core::fingerprint::is_sha256_hex(&journal.old_pointer) =>
        {
            install.root.join("versions").join(&journal.old_pointer)
        }
        InstallOwner::WindowsPerUser => return,
        _ => install.prepared_root(&journal.transaction),
    };
    let entry = retired.join(install.owner.entrypoint());
    if install
        .canonical_entry()
        .is_ok_and(|current| current != entry)
        && super::private_to_owner(&retired, true).unwrap_or(false)
        && digest_executable(&entry).is_ok_and(|digest| digest == journal.old_digest)
    {
        let _ = std::fs::remove_dir_all(&retired);
        if let Some(parent) = retired.parent() {
            let _ = sync_directory(parent);
        }
    }
}

/// A rolled-back or interrupted Windows attempt can leave its release inactive under
/// `versions/<manifest digest>`. Reclaim it only as the exact signed inventory, and keep it when
/// it is current, when the next update installs the same release (activation reuses it), or when
/// it holds unowned or changed files. The folder first moves aside under a name no installation
/// reads: Windows refuses the move while any file inside is open, so a deletion that stops partway
/// never leaves a damaged copy where a later retry of the release would reuse it.
fn retire_inactive(install: &Installation, journal: &Journal, next: &str) {
    let manifest = &journal.approval.stage.manifest;
    let key = &journal.approval.stage.manifest_digest;
    if install.owner != InstallOwner::WindowsPerUser || key == next {
        return;
    }
    let versions = install.root.join("versions");
    let inactive = versions.join(key);
    let entry = inactive.join(install.owner.entrypoint());
    let retired = versions.join(format!(".retired-{key}-{}", journal.transaction));
    if install
        .canonical_entry()
        .is_ok_and(|current| current != entry)
        && digest_executable(&entry)
            .is_ok_and(|digest| digest == manifest.entrypoint().content.sha256)
        && matches_inventory(&inactive, &manifest.files).unwrap_or(false)
        && std::fs::rename(&inactive, &retired).is_ok()
    {
        let _ = sync_directory(&versions);
        let _ = std::fs::remove_dir_all(&retired);
        let _ = sync_directory(&versions);
    }
}

/// True only when `root` holds exactly the signed files: the same names and bytes, with no
/// other entries, links or reparse points.
fn matches_inventory(root: &Path, files: &[ReleaseFile]) -> Result<bool, String> {
    let mut expected: BTreeMap<&str, &FileDigest> = files
        .iter()
        .map(|file| (file.path.as_str(), &file.content))
        .collect();
    let folders: BTreeSet<&str> = files
        .iter()
        .flat_map(|file| file.path.match_indices('/').map(|(at, _)| &file.path[..at]))
        .collect();
    let mut pending = vec![(root.to_owned(), String::new())];
    while let Some((folder, prefix)) = pending.pop() {
        if !super::private_to_owner(&folder, false)? {
            return Ok(false);
        }
        for entry in std::fs::read_dir(&folder).map_err(native_error)? {
            let entry = entry.map_err(native_error)?;
            let Ok(name) = entry.file_name().into_string() else {
                return Ok(false);
            };
            let relative = if prefix.is_empty() {
                name
            } else {
                format!("{prefix}/{name}")
            };
            if folders.contains(relative.as_str()) {
                pending.push((entry.path(), relative));
            } else if let Some(content) = expected.remove(relative.as_str()) {
                if super::digest_file(&entry.path())? != *content {
                    return Ok(false);
                }
            } else {
                return Ok(false);
            }
        }
    }
    Ok(expected.is_empty())
}

fn verify_predecessor(owner: InstallOwner, path: &Path, digest: &str) -> Result<(), String> {
    if digest_executable(&path.join(owner.entrypoint()))? != digest {
        return Err(
            "The previous application failed identity verification. Its files were retained."
                .into(),
        );
    }
    platform_identity(owner, path)
}

fn sync_parents(first: &Path, second: &Path) -> Result<(), String> {
    sync_directory(first.parent().ok_or("The installed app has no parent.")?)?;
    sync_directory(second.parent().ok_or("The staged app has no parent.")?)
}

#[cfg(target_os = "macos")]
fn swap(first: &Path, second: &Path) -> io::Result<()> {
    use std::os::unix::ffi::OsStrExt;
    let first = std::ffi::CString::new(first.as_os_str().as_bytes())?;
    let second = std::ffi::CString::new(second.as_os_str().as_bytes())?;
    // SAFETY: C strings outlive the call, and both paths are verified owner-controlled roots.
    if unsafe {
        libc::renameatx_np(
            libc::AT_FDCWD,
            first.as_ptr(),
            libc::AT_FDCWD,
            second.as_ptr(),
            libc::RENAME_SWAP,
        )
    } == 0
    {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(target_os = "linux")]
fn swap(first: &Path, second: &Path) -> io::Result<()> {
    use std::os::unix::ffi::OsStrExt;
    let first = std::ffi::CString::new(first.as_os_str().as_bytes())?;
    let second = std::ffi::CString::new(second.as_os_str().as_bytes())?;
    // SAFETY: C strings outlive the call, and both paths are verified owner-controlled roots.
    if unsafe {
        libc::renameat2(
            libc::AT_FDCWD,
            first.as_ptr(),
            libc::AT_FDCWD,
            second.as_ptr(),
            libc::RENAME_EXCHANGE,
        )
    } == 0
    {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn swap(_: &Path, _: &Path) -> io::Result<()> {
    Err(io::ErrorKind::Unsupported.into())
}

#[cfg(windows)]
pub(super) fn replace(from: &Path, to: &Path) -> io::Result<()> {
    move_file(from, to, true)
}

#[cfg(not(windows))]
pub(super) fn replace(from: &Path, to: &Path) -> io::Result<()> {
    std::fs::rename(from, to)
}

#[cfg(windows)]
fn move_new(from: &Path, to: &Path) -> io::Result<()> {
    move_file(from, to, false)
}

#[cfg(not(windows))]
fn move_new(_: &Path, _: &Path) -> io::Result<()> {
    Err(io::ErrorKind::Unsupported.into())
}

#[cfg(windows)]
fn move_file(from: &Path, to: &Path, replace: bool) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows::Win32::Storage::FileSystem::{
        MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW,
    };
    use windows::core::PCWSTR;
    let wide = |path: &Path| {
        path.as_os_str()
            .encode_wide()
            .chain(Some(0))
            .collect::<Vec<_>>()
    };
    let (from, to) = (wide(from), wide(to));
    let flags = MOVEFILE_WRITE_THROUGH
        | if replace {
            MOVEFILE_REPLACE_EXISTING
        } else {
            Default::default()
        };
    // SAFETY: both paths are owned, NUL-terminated UTF-16 strings for the call.
    unsafe { MoveFileExW(PCWSTR(from.as_ptr()), PCWSTR(to.as_ptr()), flags) }
        .map_err(|error| io::Error::other(error.to_string()))
}

pub(super) fn platform_identity(owner: InstallOwner, path: &Path) -> Result<(), String> {
    match owner {
        InstallOwner::LinuxStandalone if cfg!(target_os = "linux") => Ok(()),
        InstallOwner::MacApplication => mac_signature(path),
        InstallOwner::WindowsPerUser => windows_signature(&path.join(owner.entrypoint())),
        _ => Err("This installation owner is unqualified on this platform.".into()),
    }
}

#[cfg(target_os = "macos")]
fn mac_signature(path: &Path) -> Result<(), String> {
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};
    let team = option_env!("DEVWORKS_SIGNING_TEAM").ok_or("The app has no pinned signing team.")?;
    let requirement = format!(
        "=anchor apple generic and identifier \"com.sceneworks.devworks\" and certificate leaf[subject.OU] = \"{team}\""
    );
    let mut child = Command::new("/usr/bin/codesign")
        .args(["--verify", "--deep", "--strict", "-R", &requirement])
        .arg(path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(native_error)?;
    let deadline = Instant::now() + Duration::from_secs(20);
    while Instant::now() < deadline {
        if let Some(status) = child.try_wait().map_err(native_error)? {
            return if status.success() {
                Ok(())
            } else {
                Err(
                    "The macOS application does not match the DevWorks platform signing identity."
                        .into(),
                )
            };
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let _ = child.kill();
    let _ = child.wait();
    Err("macOS application signature verification timed out.".into())
}

#[cfg(not(target_os = "macos"))]
fn mac_signature(_: &Path) -> Result<(), String> {
    Err("macOS installation is unavailable on this host.".into())
}

#[cfg(not(windows))]
fn windows_signature(_: &Path) -> Result<(), String> {
    Err("Windows installation is unavailable on this host.".into())
}

#[cfg(windows)]
pub(super) fn windows_signature(path: &Path) -> Result<(), String> {
    super::windows_trust::verify(path)
}

#[cfg(all(test, any(target_os = "macos", target_os = "linux")))]
mod tests {
    use super::*;
    use std::fs;
    use std::fs::TryLockError;
    use std::os::unix::fs::PermissionsExt;
    use std::process::Command;

    fn executable(root: &Path, contents: &str) -> PathBuf {
        let inside = root.join("devworks");
        fs::write(&inside, format!("#!/bin/sh\nprintf '%s' '{contents}'\n")).unwrap();
        fs::set_permissions(&inside, fs::Permissions::from_mode(0o700)).unwrap();
        inside
    }

    #[test]
    fn native_atomic_exchange_keeps_the_normal_entrypoint_through_both_boundaries() {
        let scratch = devworks_test_support::TempRoot::new("app-update-exchange").created();
        let current = scratch.join("installed");
        let prepared = scratch.join("predecessor");
        fs::create_dir_all(&current).unwrap();
        fs::create_dir_all(&prepared).unwrap();
        let entry = executable(&current, "old");
        let previous_entry = executable(&prepared, "new");
        let run = |path: &Path| {
            let output = Command::new(path).output().unwrap();
            assert!(output.status.success());
            output.stdout
        };
        assert_eq!(run(&entry), b"old");
        assert_eq!(run(&previous_entry), b"new");
        swap(&current, &prepared).unwrap();
        sync_parents(&current, &prepared).unwrap();
        assert_eq!(run(&entry), b"new");
        assert_eq!(run(&previous_entry), b"old");
        swap(&current, &prepared).unwrap();
        sync_parents(&current, &prepared).unwrap();
        assert_eq!(run(&entry), b"old");
    }

    #[test]
    fn installation_gate_excludes_updater_while_another_profile_runs() {
        let scratch = devworks_test_support::TempRoot::new("app-update-ownership")
            .created()
            .respelled(|path| path.canonicalize().unwrap());
        let installed = scratch.join("installed");
        create_private_dir(&installed).unwrap();
        let owner = if cfg!(target_os = "macos") {
            InstallOwner::MacApplication
        } else {
            InstallOwner::LinuxStandalone
        };
        let install = Installation::at(owner, &installed).unwrap();
        // A process another test is spawning can hold an inherited copy of a released lock until
        // it execs, so an acquisition that must succeed waits briefly, as startup does.
        let acquire = |exclusive: bool| {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
            loop {
                match install.gate(exclusive) {
                    Err(TryLockError::WouldBlock) if std::time::Instant::now() < deadline => {
                        std::thread::sleep(std::time::Duration::from_millis(10));
                    }
                    other => return other.unwrap(),
                }
            }
        };
        let first = acquire(false);
        let second = acquire(false);
        drop(first);
        assert!(matches!(install.gate(true), Err(TryLockError::WouldBlock)));
        drop(second);
        let update = acquire(true);
        assert!(matches!(install.gate(false), Err(TryLockError::WouldBlock)));
        drop(update);
        drop(acquire(false));
    }
}

#[cfg(test)]
mod retry_tests {
    use super::*;
    use devworks_core::fingerprint::sha256_hex;
    use std::fs;

    const ENTRY: &str = InstallOwner::WindowsPerUser.entrypoint();
    const RELEASE: [(&str, &[u8]); 2] = [(ENTRY, b"new"), ("help/index.html", b"help")];

    fn write(root: &Path, relative: &str, bytes: &[u8]) {
        let path = root.join(relative);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, bytes).unwrap();
    }

    fn inventory() -> Vec<ReleaseFile> {
        RELEASE
            .iter()
            .map(|(path, bytes)| ReleaseFile {
                path: (*path).into(),
                content: FileDigest {
                    sha256: sha256_hex(bytes),
                    bytes: bytes.len() as u64,
                },
                executable: *path == ENTRY,
            })
            .collect()
    }

    #[test]
    fn inactive_release_is_reusable_only_as_the_exact_signed_inventory() {
        let scratch = devworks_test_support::TempRoot::new("app-update-inventory").created();
        let files = inventory();
        let fresh = |name: &str| {
            let root = scratch.join(name);
            for (path, bytes) in RELEASE {
                write(&root, path, bytes);
            }
            root
        };
        assert!(matches_inventory(&fresh("exact"), &files).unwrap());
        let extra = fresh("extra");
        write(&extra, "unowned.txt", b"user");
        let changed = fresh("changed");
        write(&changed, "help/index.html", b"edit");
        let missing = fresh("missing");
        fs::remove_file(missing.join("help/index.html")).unwrap();
        let folder = fresh("folder");
        fs::create_dir(folder.join("logs")).unwrap();
        for root in [extra, changed, missing, folder] {
            assert!(!matches_inventory(&root, &files).unwrap(), "{root:?}");
        }
    }

    #[cfg(windows)]
    mod windows {
        use super::*;
        use crate::app_updates::{Journal, Stage};
        use devworks_core::ports::update::{InstallApproval, ReleaseManifest, StagedRelease};
        use devworks_core::protocol::{ActorId, Id, OperationId, StoreId};
        use devworks_test_support::TempRoot;

        struct Fixture {
            scratch: TempRoot,
            install: Installation,
            old_key: String,
            old_digest: String,
            key: String,
        }

        impl Fixture {
            fn new(name: &str) -> Self {
                let scratch = TempRoot::new(name).created();
                let root = scratch.join("DevWorks");
                create_private_dir(&root).unwrap();
                let install = Installation::at(InstallOwner::WindowsPerUser, &root).unwrap();
                let old_key = "a".repeat(64);
                write(&install.root.join("versions").join(&old_key), ENTRY, b"old");
                install
                    .replace_private(&install.root, "current", old_key.as_bytes())
                    .unwrap();
                let old_digest = digest_executable(&install.canonical_entry().unwrap()).unwrap();
                Self {
                    scratch,
                    install,
                    old_key,
                    old_digest,
                    key: "b".repeat(64),
                }
            }

            fn version(&self, key: &str) -> PathBuf {
                self.install.root.join("versions").join(key)
            }

            fn current(&self) -> String {
                fs::read_to_string(self.install.root.join("current")).unwrap()
            }

            /// A new approval of the identical signed manifest with its own prepared copy.
            fn attempt(&self, transaction: char) -> (Journal, PathBuf) {
                self.release(transaction, &self.key)
            }

            /// A new approval of the signed manifest named `key`, with its own prepared copy.
            fn release(&self, transaction: char, key: &str) -> (Journal, PathBuf) {
                let id = |value: &str| Id::new(value).unwrap();
                let files = inventory();
                let journal = Journal {
                    format: 1,
                    transaction: transaction.to_string().repeat(32),
                    approval: InstallApproval {
                        operation: OperationId(id(&format!("operation-{transaction}"))),
                        proposal: id("proposal"),
                        update: id("update"),
                        revision: 1,
                        store: StoreId(id("store")),
                        epoch: 1,
                        actor: ActorId(id("actor")),
                        approved_boot: id("boot"),
                        request_sha256: key.to_owned(),
                        expires_at_ms: i64::MAX,
                        old_build: "a".repeat(40),
                        old_binary_digest: self.old_digest.clone(),
                        old_version: "1.0.0".into(),
                        old_schema_capability: 1,
                        profile_schema: 1,
                        profile_migrations: Vec::new(),
                        stage: StagedRelease {
                            manifest: ReleaseManifest {
                                format: 1,
                                product: "SceneWorks/DevWorks".into(),
                                release_id: 2,
                                tag: "v2.0.0".into(),
                                build: "b".repeat(40),
                                target: "x86_64-pc-windows-msvc".into(),
                                owner: InstallOwner::WindowsPerUser,
                                archive: files[0].content.clone(),
                                archive_asset: "bundle".into(),
                                help_digest: key.to_owned(),
                                migrations: Vec::new(),
                                files,
                                destructive_migration: false,
                                human_author: None,
                            },
                            manifest_digest: key.to_owned(),
                        },
                    },
                    profile: self.scratch.join("profile"),
                    parent: 0,
                    parent_birth: String::new(),
                    helper_cookie_digest: String::new(),
                    candidate_cookie_digest: None,
                    installer_pid: None,
                    installer_birth: None,
                    old_pointer: self.old_key.clone(),
                    old_digest: self.old_digest.clone(),
                    stage: Stage::ReplaceIntent,
                    detail: String::new(),
                };
                let prepared = self.install.prepared_root(&journal.transaction);
                create_private_dir(&prepared).unwrap();
                for (path, bytes) in RELEASE {
                    write(&prepared, path, bytes);
                }
                (journal, prepared)
            }
        }

        #[test]
        fn identical_release_installs_again_after_rollback() {
            let fixture = Fixture::new("app-update-retry-rollback");
            let (first, prepared) = fixture.attempt('1');
            activate(&fixture.install, &first, &prepared).unwrap();
            assert_eq!(fixture.current(), fixture.key);
            assert!(!prepared.exists());
            // Rollback restores the pointer after verifying the predecessor. Hosted runners
            // have no SceneWorks-signed image, so Authenticode is qualified separately.
            fixture
                .install
                .replace_private(&fixture.install.root, "current", fixture.old_key.as_bytes())
                .unwrap();
            let (second, prepared) = fixture.attempt('2');
            activate(&fixture.install, &second, &prepared).unwrap();
            assert_eq!(fixture.current(), fixture.key);
            assert!(!prepared.exists());
            assert!(matches_inventory(&fixture.version(&fixture.key), &inventory()).unwrap());
            assert_eq!(
                fs::read(fixture.version(&fixture.old_key).join(ENTRY)).unwrap(),
                b"old"
            );
        }

        #[test]
        fn interrupted_activation_retries_and_keeps_changed_inactive_files() {
            let fixture = Fixture::new("app-update-retry-interrupted");
            let (first, prepared) = fixture.attempt('1');
            // The process stops after the version move and before the pointer write.
            move_new(&prepared, &fixture.version(&fixture.key)).unwrap();
            remove_unused(&fixture.install, &first);
            assert_eq!(fixture.current(), fixture.old_key);

            let unowned = fixture.version(&fixture.key).join("unowned.txt");
            fs::write(&unowned, b"user").unwrap();
            let (second, prepared) = fixture.attempt('2');
            let error = activate(&fixture.install, &second, &prepared).unwrap_err();
            assert!(error.contains("unowned or changed"), "{error}");
            assert_eq!(fixture.current(), fixture.old_key);
            assert_eq!(fs::read(&unowned).unwrap(), b"user");
            assert_eq!(
                fs::read(fixture.version(&fixture.old_key).join(ENTRY)).unwrap(),
                b"old"
            );
            remove_unused(&fixture.install, &second);

            fs::remove_file(&unowned).unwrap();
            let (third, prepared) = fixture.attempt('3');
            activate(&fixture.install, &third, &prepared).unwrap();
            assert_eq!(fixture.current(), fixture.key);
            assert!(!prepared.exists());
        }

        /// Release A is activated and rolled back. The next update starts and installs release B.
        fn roll_back_then_start(fixture: &Fixture, next: &str, change_inactive: bool) -> Journal {
            let (mut first, prepared) = fixture.attempt('1');
            activate(&fixture.install, &first, &prepared).unwrap();
            fixture
                .install
                .replace_private(&fixture.install.root, "current", fixture.old_key.as_bytes())
                .unwrap();
            first.stage = Stage::RolledBack;
            if change_inactive {
                fs::write(fixture.version(&fixture.key).join("unowned.txt"), b"user").unwrap();
            }
            retire_previous(&fixture.install, &first, next);
            first
        }

        #[test]
        fn a_different_release_reclaims_the_exact_rolled_back_release() {
            let fixture = Fixture::new("app-update-retire-rolled-back");
            let other = "c".repeat(64);
            roll_back_then_start(&fixture, &other, false);
            assert!(!fixture.version(&fixture.key).exists());
            assert_eq!(fixture.current(), fixture.old_key);

            let (next, prepared) = fixture.release('2', &other);
            activate(&fixture.install, &next, &prepared).unwrap();
            assert_eq!(fixture.current(), other);
            assert!(!fixture.version(&fixture.key).exists());
            assert!(matches_inventory(&fixture.version(&other), &inventory()).unwrap());
        }

        #[test]
        fn a_changed_rolled_back_release_is_kept() {
            let fixture = Fixture::new("app-update-keep-changed-rolled-back");
            let other = "c".repeat(64);
            roll_back_then_start(&fixture, &other, true);
            let unowned = fixture.version(&fixture.key).join("unowned.txt");
            assert_eq!(fs::read(&unowned).unwrap(), b"user");
            assert_eq!(
                fs::read(fixture.version(&fixture.key).join(ENTRY)).unwrap(),
                b"new"
            );
            assert_eq!(fixture.current(), fixture.old_key);
            assert_eq!(
                fs::read(fixture.version(&fixture.old_key).join(ENTRY)).unwrap(),
                b"old"
            );
            let (next, prepared) = fixture.release('2', &other);
            activate(&fixture.install, &next, &prepared).unwrap();
            assert_eq!(fixture.current(), other);
            assert_eq!(fs::read(&unowned).unwrap(), b"user");
        }

        #[test]
        fn a_retried_rolled_back_release_is_kept_and_reused() {
            let fixture = Fixture::new("app-update-keep-retried-rolled-back");
            let key = fixture.key.clone();
            roll_back_then_start(&fixture, &key, false);
            assert!(matches_inventory(&fixture.version(&key), &inventory()).unwrap());
            let (retry, prepared) = fixture.attempt('2');
            activate(&fixture.install, &retry, &prepared).unwrap();
            assert_eq!(fixture.current(), key);
            assert!(!prepared.exists());
        }

        #[test]
        fn a_failed_release_that_is_still_current_is_kept() {
            let fixture = Fixture::new("app-update-keep-current-failed");
            let (mut first, prepared) = fixture.attempt('1');
            activate(&fixture.install, &first, &prepared).unwrap();
            first.stage = Stage::Recovered;
            retire_previous(&fixture.install, &first, &"c".repeat(64));
            assert_eq!(fixture.current(), fixture.key);
            assert!(matches_inventory(&fixture.version(&fixture.key), &inventory()).unwrap());
        }
    }
}
