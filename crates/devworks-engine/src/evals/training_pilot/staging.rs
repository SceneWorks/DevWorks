//! Unpublished artifacts for pilots that consume revocable native captures.
use super::*;
use std::sync::atomic::AtomicBool;

pub(super) struct PilotStage {
    pub root: PathBuf,
    destination: PathBuf,
}

fn io(path: &Path, e: std::io::Error) -> TrainingPilotError {
    TrainingPilotError::Io {
        path: path.display().to_string(),
        reason: e.to_string(),
    }
}

impl PilotStage {
    pub fn new(destination: &Path) -> Result<Self, TrainingPilotError> {
        reject_parent_dir_components(destination, "artifact_root")?;
        fs::create_dir_all(destination).map_err(|e| io(destination, e))?;
        let root = unique_engine_staging_path(destination, ".pilot-pending");
        let dir = &mut fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            dir.mode(0o700);
        }
        dir.create(&root).map_err(|e| io(&root, e))?;
        Ok(Self {
            root,
            destination: destination.into(),
        })
    }

    // Move only verified output leaves. Other steps and unrelated files can coexist in the
    // caller's artifact directory. Replaced leaves remain recoverable until the writer commits.
    pub fn publish(
        self,
        provenance: &PilotProvenanceManifest,
    ) -> Result<Publication, StorageError> {
        let mut publication = Publication {
            stage: self,
            moved: vec![],
            committed: AtomicBool::new(false),
        };
        for step in &provenance.training.step_ledger {
            let name = format!("step-{:04}", step.step);
            publication.move_leaf(&Path::new("candidates").join(&name).join("peft"))?;
            publication.move_leaf(&Path::new("resume").join(&name))?;
        }
        if provenance.model.selected_peft_receipt.is_some() {
            publication.move_leaf(Path::new("selected_peft"))?;
        }
        publication.move_leaf(Path::new("provenance_manifest.json"))?;
        Ok(publication)
    }
}
impl Drop for PilotStage {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

pub(super) struct Publication {
    stage: PilotStage,
    moved: Vec<(PathBuf, Option<PathBuf>)>,
    committed: AtomicBool,
}

impl Publication {
    fn move_leaf(&mut self, rel: &Path) -> Result<(), StorageError> {
        let fail = |_: std::io::Error| StorageError::ViewUnavailable;
        let src = self.stage.root.join(rel);
        let dst = self.stage.destination.join(rel);
        if fs::symlink_metadata(&src)
            .map_err(fail)?
            .file_type()
            .is_symlink()
        {
            return Err(StorageError::ScopeDenied);
        }
        let mut parent = self.stage.destination.clone();
        for component in rel.parent().ok_or(StorageError::ScopeDenied)?.components() {
            parent.push(component);
            match fs::symlink_metadata(&parent) {
                Ok(meta) if meta.is_dir() => {}
                Ok(_) => return Err(StorageError::ScopeDenied),
                Err(e) if e.kind() == ErrorKind::NotFound => {
                    fs::create_dir(&parent).map_err(fail)?
                }
                Err(e) => return Err(fail(e)),
            }
        }
        let backup = match fs::symlink_metadata(&dst) {
            Ok(meta) if meta.file_type().is_symlink() => return Err(StorageError::ScopeDenied),
            Ok(_) => {
                let backup = self
                    .stage
                    .root
                    .join(format!(".backup-{}", self.moved.len()));
                fs::rename(&dst, &backup).map_err(fail)?;
                Some(backup)
            }
            Err(e) if e.kind() == ErrorKind::NotFound => None,
            Err(e) => return Err(fail(e)),
        };
        self.moved.push((dst.clone(), backup));
        fs::rename(src, dst).map_err(fail)
    }
    pub fn commit(&self) {
        self.committed.store(true, Ordering::Release);
    }
}
impl Drop for Publication {
    fn drop(&mut self) {
        if !self.committed.load(Ordering::Acquire) {
            for (i, (dst, backup)) in self.moved.iter().enumerate().rev() {
                let _ = fs::rename(dst, self.stage.root.join(format!(".rollback-{i}")));
                if let Some(previous) = backup {
                    let _ = fs::rename(previous, dst);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn optimized_training_uncommitted_checkpoints_and_resume_are_discarded() {
        let root = unique_engine_staging_path(&std::env::temp_dir(), "pilot-stage-test");
        let stage = PilotStage::new(&root).unwrap();
        let leaf = Path::new("resume/step-0001");
        fs::create_dir_all(stage.root.join(leaf)).unwrap();
        fs::write(stage.root.join(leaf).join("complete"), b"new").unwrap();
        fs::create_dir_all(root.join(leaf)).unwrap();
        fs::write(root.join(leaf).join("complete"), b"prior").unwrap();
        let mut publication = Publication {
            stage,
            moved: vec![],
            committed: AtomicBool::new(false),
        };
        publication.move_leaf(leaf).unwrap();
        assert!(
            publication
                .move_leaf(Path::new("candidates/step-0001"))
                .is_err()
        );
        drop(publication);
        assert_eq!(
            fs::read(root.join(leaf).join("complete")).unwrap(),
            b"prior"
        );
        assert!(!root.join("candidates/step-0001").exists());
        fs::remove_dir_all(root).unwrap();
    }
}
