use std::collections::BTreeSet;
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};

use devworks_core::authority::destructive::{EntryKind, FilesystemResolver};
use devworks_core::authority::reads::{ReadRefusal, ReadRequest, ReadRoot, VerifiedReader};
use devworks_core::fingerprint::is_lower_hex;
use devworks_core::ports::diagnostics::Metric;
use devworks_core::ports::storage::Cancellation;
use sha2::{Digest, Sha256};

use super::{Snapshot, SnapshotError, check_cancel};
use crate::fs::NativeFilesystem;
use crate::local_inference::catalog::SnapshotFile;

const HEADROOM_BYTES: u64 = 16 * 1024 * 1024;

pub(super) fn ensure_root(root: &Path) -> Result<(), SnapshotError> {
    match fs::create_dir(root) {
        Ok(()) => sync_dir(root.parent().ok_or(SnapshotError::Unavailable)?)?,
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error.into()),
    }
    read_root(root, "managed snapshot directory")?;
    Ok(())
}

pub(super) fn check_disk(root: &Path, snapshot: &Snapshot) -> Result<(), SnapshotError> {
    let (available, _) = crate::storage::sqlite::diagnostics::volume(root);
    let Metric::Available(available) = available else {
        return Err(SnapshotError::SpaceUnknown);
    };
    let required = snapshot.installed_bytes().saturating_add(HEADROOM_BYTES);
    if available < required {
        Err(SnapshotError::Space {
            required,
            available,
        })
    } else {
        Ok(())
    }
}

fn read_root(path: &Path, label: &str) -> Result<ReadRoot, SnapshotError> {
    let resolved = NativeFilesystem::new()
        .resolve(
            path.to_str()
                .ok_or_else(|| SnapshotError::Invalid(label.into()))?,
            None,
        )
        .map_err(|_| SnapshotError::Invalid(label.into()))?;
    match resolved.entry_kind {
        EntryKind::Directory => Ok(ReadRoot {
            location: resolved.entry.path,
            identity: resolved.entry.identity,
        }),
        EntryKind::Missing => Err(SnapshotError::Missing(label.into())),
        _ => Err(SnapshotError::Invalid(label.into())),
    }
}

fn open_file(
    root: &ReadRoot,
    rel: &str,
    size: u64,
    allow_hard_links: bool,
) -> Result<Box<dyn Read + Send>, ReadRefusal> {
    NativeFilesystem::new()
        .open(&ReadRequest {
            root,
            relative: rel,
            max_bytes: size,
            allow_hard_links,
        })
        .map(|file| file.reader)
}

fn refusal(error: ReadRefusal, label: &str) -> SnapshotError {
    match error {
        ReadRefusal::NotFound => SnapshotError::Missing(label.into()),
        _ => SnapshotError::Invalid(label.into()),
    }
}

fn path_below(root: &Path, relative: &str) -> PathBuf {
    relative
        .split('/')
        .fold(root.to_path_buf(), |path, part| path.join(part))
}

pub(super) struct Import {
    root: ReadRoot,
    cache_blobs: Option<ReadRoot>,
}

impl Import {
    pub(super) fn new(path: &Path, snapshot: &Snapshot) -> Result<Self, SnapshotError> {
        if !path.is_absolute() {
            return Err(SnapshotError::Invalid("import directory".into()));
        }
        let mut root = read_root(path, "import directory")?;
        let mut cursor = root.location.as_path();
        if !snapshot.subfolder.is_empty()
            && cursor.file_name().and_then(|s| s.to_str()) == Some(&snapshot.subfolder)
        {
            cursor = cursor.parent().ok_or(SnapshotError::Unavailable)?;
        }
        let cache_blobs = cache_blobs(cursor, snapshot);
        if !snapshot.subfolder.is_empty() && !root.location.join("config.json").is_file() {
            root = read_root(
                &root.location.join(&snapshot.subfolder),
                "selected snapshot subfolder",
            )?;
        }
        Ok(Self { root, cache_blobs })
    }

    pub(super) fn open(&self, file: &SnapshotFile) -> Result<Box<dyn Read + Send>, SnapshotError> {
        let label = file.install_path.as_str();
        match open_file(&self.root, label, file.bytes, true) {
            Ok(reader) => Ok(reader),
            Err(ReadRefusal::LinkRefused) => self.open_cache_link(file),
            Err(error) => Err(refusal(error, label)),
        }
    }

    fn open_cache_link(&self, file: &SnapshotFile) -> Result<Box<dyn Read + Send>, SnapshotError> {
        let invalid = || SnapshotError::Invalid(file.install_path.clone());
        let blobs = self.cache_blobs.as_ref().ok_or_else(invalid)?;
        let link = path_below(&self.root.location, &file.install_path);
        let prefix = link.parent().ok_or_else(invalid)?;
        let link_target = fs::read_link(&link).map_err(|_| invalid())?;

        // HF cache symlinks are relative paths into this exact repository's sibling blobs
        // directory. Open that recorded root without following any links, including the blob.
        let mut target = prefix.to_path_buf();
        for component in link_target.components() {
            match component {
                Component::Normal(part) => target.push(part),
                Component::ParentDir if target.pop() => {}
                Component::CurDir => {}
                _ => return Err(invalid()),
            }
        }
        let name = target
            .file_name()
            .and_then(|s| s.to_str())
            .ok_or_else(invalid)?;
        if target.parent() != Some(&blobs.location)
            || !(is_lower_hex(name, 40) || is_lower_hex(name, 64))
        {
            return Err(invalid());
        }
        open_file(blobs, name, file.bytes, true).map_err(|e| refusal(e, &file.install_path))
    }
}

fn cache_blobs(snapshot_path: &Path, snapshot: &Snapshot) -> Option<ReadRoot> {
    let snapshots = snapshot_path.parent()?;
    let repository = snapshots.parent()?;
    let name = format!(
        "models--{}",
        snapshot.artifact.repository.replace('/', "--")
    );
    if snapshot_path.file_name()?.to_str()? == snapshot.artifact.revision
        && snapshots.file_name()?.to_str()? == "snapshots"
        && repository.file_name()?.to_str()? == name
    {
        read_root(&repository.join("blobs"), "Hugging Face cache blobs").ok()
    } else {
        None
    }
}

pub(super) fn stage_file(
    stage: &Path,
    file: &SnapshotFile,
    mut input: Box<dyn Read + Send>,
    cancel: &[Cancellation],
    progress: &mut dyn FnMut(u64),
) -> Result<(), SnapshotError> {
    let path = path_below(stage, &file.install_path);
    fs::create_dir_all(path.parent().ok_or(SnapshotError::Unavailable)?)?;
    let mut output = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)?;
    verify_stream(file, &mut input, cancel, &mut |chunk| {
        output.write_all(chunk)?;
        progress(chunk.len() as u64);
        Ok(())
    })?;
    output.sync_all()?;
    Ok(())
}

fn verify_stream(
    file: &SnapshotFile,
    reader: &mut dyn Read,
    cancel: &[Cancellation],
    write: &mut dyn FnMut(&[u8]) -> io::Result<()>,
) -> Result<(), SnapshotError> {
    let invalid = || SnapshotError::Invalid(file.install_path.clone());
    let mut digest = Sha256::new();
    let mut count = 0u64;
    let mut buffer = vec![0u8; 256 * 1024];
    loop {
        check_cancel(cancel)?;
        let read = match reader.read(&mut buffer) {
            Ok(read) => read,
            Err(error) => {
                check_cancel(cancel)?;
                return Err(error.into());
            }
        };
        if read == 0 {
            break;
        }
        count = count
            .checked_add(read as u64)
            .filter(|n| *n <= file.bytes)
            .ok_or_else(invalid)?;
        digest.update(&buffer[..read]);
        write(&buffer[..read])?;
    }
    check_cancel(cancel)?;
    if count != file.bytes {
        return Err(invalid());
    }
    if !digest
        .finalize()
        .iter()
        .zip(file.sha256.as_bytes().as_chunks::<2>().0)
        .all(|(&byte, &text)| {
            const HEX: &[u8; 16] = b"0123456789abcdef";
            text == [HEX[(byte >> 4) as usize], HEX[(byte & 15) as usize]]
        })
    {
        return Err(invalid());
    }
    Ok(())
}

pub(super) fn verify(
    root: &Path,
    snapshot: &Snapshot,
    cancel: &[Cancellation],
) -> Result<(), SnapshotError> {
    check_cancel(cancel)?;
    let managed_parent = root.parent().ok_or(SnapshotError::Unavailable)?;
    read_root(managed_parent, "managed snapshot directory")?;
    let root = read_root(root, "snapshot directory")?;
    let directories = verify_entries(&root.location, snapshot, cancel)?;
    for file in &snapshot.files {
        let mut input = open_file(&root, &file.install_path, file.bytes, false)
            .map_err(|error| refusal(error, &file.install_path))?;
        verify_stream(file, &mut input, cancel, &mut |_| Ok(()))?;
    }
    // For the staged tree, flush the deepest directories before publishing their parent entry.
    if root
        .location
        .file_name()
        .is_some_and(|name| name.to_string_lossy().starts_with(".incoming-"))
    {
        for directory in directories.into_iter().rev() {
            sync_dir(&directory)?;
        }
    }
    Ok(())
}

fn verify_entries(
    root: &Path,
    snapshot: &Snapshot,
    cancel: &[Cancellation],
) -> Result<Vec<PathBuf>, SnapshotError> {
    let mut expected_files = BTreeSet::new();
    let mut expected_dirs = BTreeSet::new();
    for file in &snapshot.files {
        let path = path_below(root, &file.install_path);
        for dir in path.ancestors().skip(1).take_while(|dir| *dir != root) {
            expected_dirs.insert(dir.to_path_buf());
        }
        expected_files.insert(path);
    }
    let mut queue = vec![root.to_path_buf()];
    let mut cursor = 0;
    while cursor < queue.len() {
        check_cancel(cancel)?;
        for entry in fs::read_dir(&queue[cursor])? {
            check_cancel(cancel)?;
            let entry = entry?;
            let kind = entry.file_type()?;
            let path = entry.path();
            if kind.is_dir() && expected_dirs.remove(&path) {
                // The platform resolver also rejects Windows reparse-point directories.
                read_root(&path, "snapshot subdirectory")?;
                queue.push(path);
            } else if !kind.is_file() || !expected_files.remove(&path) {
                return Err(SnapshotError::Invalid("installed file inventory".into()));
            }
        }
        cursor += 1;
    }
    if !expected_files.is_empty() || !expected_dirs.is_empty() {
        return Err(SnapshotError::Missing("installed file inventory".into()));
    }
    Ok(queue)
}

pub(super) fn cleanup(root: &Path) -> Result<(), SnapshotError> {
    let root = match read_root(root, "managed snapshot directory") {
        Ok(root) => root.location,
        Err(SnapshotError::Missing(_)) => return Ok(()),
        Err(error) => return Err(error),
    };
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if name.starts_with(".incoming-") || name.starts_with(".retired-") {
            // Never open a linked recovery directory or traverse a Windows reparse point.
            if read_root(&entry.path(), "abandoned snapshot").is_ok() {
                fs::remove_dir_all(entry.path())?;
            }
        }
    }
    Ok(())
}

pub(super) fn publish(root: &Path, stage: &Path, identity: &str) -> Result<(), SnapshotError> {
    let destination = root.join(identity);
    let retired = match fs::symlink_metadata(&destination) {
        Ok(_) => {
            let retired = tempfile::Builder::new()
                .prefix(".retired-")
                .tempdir_in(root)?;
            rename(&destination, &retired.path().join("previous"))?;
            Some(retired)
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return Err(error.into()),
    };
    if let Err(error) = rename(stage, &destination) {
        if let Some(retired) = retired {
            let retired = retired.keep();
            if rename(&retired.join("previous"), &destination).is_ok() {
                let _ = fs::remove_dir(&retired);
            }
        }
        return Err(error.into());
    }
    sync_dir(root)?;
    Ok(())
}

#[cfg(unix)]
fn sync_dir(path: &Path) -> io::Result<()> {
    fs::File::open(path)?.sync_all()
}
#[cfg(not(unix))]
fn sync_dir(_: &Path) -> io::Result<()> {
    Ok(())
}

#[cfg(windows)]
fn rename(from: &Path, to: &Path) -> io::Result<()> {
    crate::fs::artifacts::durable::rename(from, to, false)
}
#[cfg(not(windows))]
fn rename(from: &Path, to: &Path) -> io::Result<()> {
    fs::rename(from, to)
}
