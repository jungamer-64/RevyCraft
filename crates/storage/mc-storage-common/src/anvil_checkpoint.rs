use crate::StorageError;
use std::fs::{self, File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};

const STAGE: &str = ".revy-anvil-stage";
const PENDING: &str = ".revy-anvil-pending";
const LOCK: &str = ".revy-anvil.lock";
const DATA_DIRECTORIES: [&str; 2] = ["region", "playerdata"];

/// Keeps readers and publishers of the checkpoint serialized through recovery and file access.
pub struct AnvilWorld<'a> {
    path: &'a Path,
    _lock: File,
}

impl<'a> AnvilWorld<'a> {
    /// Opens an existing world and completes any committed checkpoint before exposing its files.
    ///
    /// # Errors
    ///
    /// Fails on a lock error or when the last committed checkpoint cannot be applied. In the
    /// latter case `CheckpointPending` means a subsequent open must finish the same checkpoint.
    pub fn open(path: &'a Path) -> Result<Option<Self>, StorageError> {
        if !path.try_exists()? {
            return Ok(None);
        }
        Self::lock(path).map(Some)
    }

    fn lock(path: &'a Path) -> Result<Self, StorageError> {
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path.join(LOCK))?;
        lock.lock()?;
        let world = Self { path, _lock: lock };
        world.finish_publication()?;
        Ok(world)
    }

    #[must_use]
    pub const fn path(&self) -> &Path {
        self.path
    }

    fn finish_publication(&self) -> Result<(), StorageError> {
        let pending = self.path.join(PENDING);
        let result = pending.try_exists().and_then(|exists| {
            if exists {
                apply_pending(self.path, &pending)?;
            }
            Ok(())
        });
        result.map_err(|error| StorageError::CheckpointPending(error.to_string()))
    }
}

/// Encodes a checkpoint into a staging directory with the world's Anvil layout, then publishes it.
///
/// Existing files can be read by the encoder for format-specific merges while this call holds the
/// world lock. The encoder writes only into the staging directory. The directory rename records
/// the commit for process-interruption recovery. Each subsequent file rename consumes its staged
/// entry, so recovery can continue without applying any entry twice. All checkpoint readers use
/// the same world lock and finish recovery before reading. The protocol covers process interruption.
///
/// # Errors
///
/// An encoding or staging error leaves the existing Anvil files available. `CheckpointPending`
/// means the checkpoint has committed and will be applied before any subsequent read or save.
pub fn save_anvil_checkpoint(
    path: &Path,
    encode: impl FnOnce(&Path) -> Result<(), StorageError>,
) -> Result<(), StorageError> {
    fs::create_dir_all(path)?;
    let world = AnvilWorld::lock(path)?;
    let stage = path.join(STAGE);
    remove_if_present(&stage)?;
    fs::create_dir(&stage)?;
    for directory in DATA_DIRECTORIES {
        fs::create_dir_all(path.join(directory))?;
        fs::create_dir(stage.join(directory))?;
    }
    encode(&stage)?;
    for (source, target) in checkpoint_files(path, &stage)? {
        require_file(&source)?;
        if target.try_exists()? {
            require_file(&target)?;
        }
    }

    fs::rename(&stage, path.join(PENDING))?;
    world.finish_publication()
}

fn apply_pending(path: &Path, pending: &Path) -> io::Result<()> {
    for (source, target) in checkpoint_files(path, pending)? {
        fs::rename(source, target)?;
    }
    fs::remove_dir_all(pending)
}

fn checkpoint_files(path: &Path, staging: &Path) -> io::Result<Vec<(PathBuf, PathBuf)>> {
    let mut files = Vec::new();
    for directory in DATA_DIRECTORIES {
        let entries = match fs::read_dir(staging.join(directory)) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        for entry in entries {
            let entry = entry?;
            files.push((entry.path(), path.join(directory).join(entry.file_name())));
        }
    }
    let level = staging.join("level.dat");
    if level.try_exists()? {
        files.push((level, path.join("level.dat")));
    }
    Ok(files)
}

fn require_file(path: &Path) -> io::Result<()> {
    if fs::symlink_metadata(path)?.is_file() {
        return Ok(());
    }
    Err(io::Error::new(
        io::ErrorKind::InvalidData,
        format!(
            "Anvil checkpoint path {} is not a regular file",
            path.display()
        ),
    ))
}

fn remove_if_present(path: &Path) -> io::Result<()> {
    match fs::remove_dir_all(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failed_encoding_keeps_the_published_files() -> Result<(), StorageError> {
        let world = tempfile::tempdir()?;
        let path = world.path();
        save_anvil_checkpoint(path, |stage| {
            fs::write(stage.join("level.dat"), b"current")?;
            fs::write(stage.join("region/r.0.0.mca"), b"current region")?;
            Ok(())
        })?;
        let result = save_anvil_checkpoint(path, |stage| {
            fs::write(stage.join("level.dat"), b"candidate")?;
            fs::write(stage.join("region/r.0.0.mca"), b"candidate region")?;
            Err(StorageError::InvalidData(
                "player cannot be encoded".to_string(),
            ))
        });
        assert!(matches!(result, Err(StorageError::InvalidData(_))));
        let world = AnvilWorld::open(path)?.expect("published world exists");
        assert_eq!(fs::read(world.path().join("level.dat"))?, b"current");
        assert_eq!(
            fs::read(world.path().join("region/r.0.0.mca"))?,
            b"current region"
        );
        Ok(())
    }

    #[test]
    fn opening_completes_the_remaining_files_of_a_committed_checkpoint() -> Result<(), StorageError>
    {
        let world = tempfile::tempdir()?;
        let path = world.path();
        let pending = path.join(PENDING);
        fs::create_dir_all(pending.join("region"))?;
        fs::create_dir(path.join("region"))?;
        fs::write(path.join("level.dat"), b"previous level")?;
        fs::write(path.join("region/r.0.0.mca"), b"already replaced")?;
        fs::write(pending.join("region/r.1.0.mca"), b"pending region")?;
        fs::write(pending.join("level.dat"), b"pending level")?;

        let opened = AnvilWorld::open(path)?.expect("committed world exists");
        assert_eq!(fs::read(opened.path().join("level.dat"))?, b"pending level");
        assert_eq!(
            fs::read(opened.path().join("region/r.0.0.mca"))?,
            b"already replaced"
        );
        assert_eq!(
            fs::read(opened.path().join("region/r.1.0.mca"))?,
            b"pending region"
        );
        assert!(!pending.try_exists()?);
        Ok(())
    }
}
