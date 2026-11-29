//! Separate SQLite and artifact roots for native managed routing experiments.
use super::{DATABASE_FILE, SqliteConfig, SqliteStore};
use devworks_core::{
    ports::{
        Clock, IdSource,
        storage::{AccessMode, ApplicationStore, StorageError},
    },
    protocol::{ActorId, Id, StoreId},
    services::evals::managed_profile::{OpenedProfile, ProfileIds, ProfileKey, ProfileStores},
};
use std::{
    fs, io,
    path::{Path, PathBuf},
    sync::Arc,
};

pub struct SqliteManagedProfiles {
    directory: PathBuf,
    clock: Arc<dyn Clock>,
    ids: Arc<dyn IdSource>,
}
impl SqliteManagedProfiles {
    /// The composition root supplies the application's existing private data root.
    pub fn new(data_root: PathBuf, clock: Arc<dyn Clock>, ids: Arc<dyn IdSource>) -> Self {
        Self {
            directory: data_root.join("managed-trials"),
            clock,
            ids,
        }
    }
    fn path(&self, key: &ProfileKey) -> Result<PathBuf, StorageError> {
        Ok(self.directory.join(key.digest()?.as_str()))
    }
    /// The host constructs its native artifact service under this specific child's roots.
    pub fn artifact_root(&self, key: &ProfileKey) -> Result<PathBuf, StorageError> {
        self.path(key)
    }
}

fn checked_directory(path: &Path, create: bool) -> Result<(), StorageError> {
    if create {
        match crate::git_transport::private_directory(path) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(_) => return Err(StorageError::ViewUnavailable),
        }
    }
    let metadata = fs::symlink_metadata(path).map_err(|_| StorageError::ViewUnavailable)?;
    if !metadata.is_dir() || metadata.file_type().is_symlink() {
        return Err(StorageError::ScopeDenied);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if metadata.permissions().mode() & 0o077 != 0 {
            return Err(StorageError::ScopeDenied);
        }
    }
    Ok(())
}
impl ProfileStores for SqliteManagedProfiles {
    fn open(
        &self,
        key: &ProfileKey,
        expected: Option<&StoreId>,
    ) -> Result<OpenedProfile, StorageError> {
        checked_directory(&self.directory, expected.is_none())?;
        let path = self.path(key)?;
        checked_directory(&path, expected.is_none())?;
        let marker = path.join("profile.key");
        match fs::symlink_metadata(&marker) {
            Ok(metadata)
                if metadata.is_file()
                    && !metadata.file_type().is_symlink()
                    && metadata.len() == 64
                    && fs::read(&marker).ok().as_deref()
                        == Some(key.digest()?.as_str().as_bytes()) => {}
            Err(e)
                if e.kind() == io::ErrorKind::NotFound
                    && expected.is_none()
                    && !path.join(DATABASE_FILE).exists() =>
            {
                use std::io::Write;
                let mut f = std::fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(marker)
                    .map_err(|_| StorageError::Busy)?;
                f.write_all(key.digest()?.as_str().as_bytes())
                    .and_then(|()| f.sync_all())
                    .map_err(|_| StorageError::ViewUnavailable)?;
            }
            _ => return Err(StorageError::ScopeDenied),
        }
        match fs::symlink_metadata(path.join(DATABASE_FILE)) {
            Ok(metadata) if !metadata.is_file() || metadata.file_type().is_symlink() => {
                return Err(StorageError::ScopeDenied);
            }
            Ok(_) => {
                // Recovery must authenticate the existing database before opening a writable boot.
                if let Some(expected) = expected {
                    let db = rusqlite::Connection::open_with_flags(
                        path.join(DATABASE_FILE),
                        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY
                            | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
                    )
                    .map_err(|_| StorageError::ViewUnavailable)?;
                    let actual: String = db
                        .query_row(
                            "SELECT store_id FROM store_meta WHERE singleton=1",
                            [],
                            |r| r.get(0),
                        )
                        .map_err(|_| StorageError::ViewUnavailable)?;
                    if expected.0.as_str() != actual {
                        return Err(StorageError::ScopeDenied);
                    }
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound && expected.is_none() => {}
            Err(_) => return Err(StorageError::ViewUnavailable),
        }
        let ids = Arc::new(ProfileIds::new(self.ids.clone()));
        let actor = ActorId(
            Id::new(format!("trial-host-{}", key.digest()?.as_str())).expect("bounded trial host"),
        );
        let store = Arc::new(SqliteStore::open(SqliteConfig::new(
            path.clone(),
            self.clock.clone(),
            ids.clone(),
            actor,
        ))?);
        let info = store.info();
        if !matches!(info.access, AccessMode::ReadWrite)
            || info.store_id == key.parent_store
            || expected.is_some_and(|id| id != &info.store_id)
        {
            return Err(StorageError::ScopeDenied);
        }
        let artifacts = Arc::new(devworks_core::services::artifacts::ArtifactService::new(
            Arc::new(crate::fs::artifacts::NativeArtifactFiles::new(
                path.clone(),
                path.join("cache"),
            )),
            Arc::new(crate::fs::sources::HostArtifactSources::new(
                self.clock.clone(),
                ids.clone(),
            )),
            Arc::new(crate::fs::NativeFilesystem::new()),
            self.clock.clone(),
            ids.clone(),
        ));
        Ok(OpenedProfile {
            store,
            ids,
            artifacts,
        })
    }
}
