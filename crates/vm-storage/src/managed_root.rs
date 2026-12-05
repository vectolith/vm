use crate::StorageError;
use std::{
    fs::{self, DirBuilder},
    os::unix::fs::{DirBuilderExt, MetadataExt},
    path::{Path, PathBuf},
};
use vm_core::{InstanceId, VolumeId};

/// Canonical, service-private directory used for tenant instance disks.
#[derive(Debug, Clone)]
pub struct ManagedDiskRoot {
    path: PathBuf,
}

impl ManagedDiskRoot {
    pub fn open(path: impl AsRef<Path>) -> Result<Self, StorageError> {
        let requested = path.as_ref();
        if !requested.is_absolute() {
            return Err(StorageError::RelativePath);
        }
        match fs::symlink_metadata(requested) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                return Err(StorageError::InvalidMetadata(
                    "disk root must not be a symbolic link".into(),
                ));
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let parent = requested
                    .parent()
                    .filter(|p| !p.as_os_str().is_empty())
                    .ok_or_else(|| {
                        StorageError::InvalidMetadata("disk root must have a parent".into())
                    })?;
                if !parent.is_dir() {
                    return Err(StorageError::ParentMissing(parent.to_path_buf()));
                }
                DirBuilder::new()
                    .mode(0o700)
                    .create(requested)
                    .map_err(|error| {
                        StorageError::InvalidMetadata(format!(
                            "cannot create private disk root: {error}"
                        ))
                    })?;
            }
            Err(error) => return Err(StorageError::InvalidMetadata(error.to_string())),
        }
        let canonical = requested
            .canonicalize()
            .map_err(|error| StorageError::InvalidMetadata(error.to_string()))?;
        let metadata = fs::symlink_metadata(&canonical)
            .map_err(|error| StorageError::InvalidMetadata(error.to_string()))?;
        if !metadata.file_type().is_dir() {
            return Err(StorageError::InvalidMetadata(
                "disk root is not a directory".into(),
            ));
        }
        if metadata.mode() & 0o077 != 0 {
            return Err(StorageError::InvalidMetadata(
                "disk root must not grant group or other permissions".into(),
            ));
        }
        if metadata.uid() != unsafe { libc::geteuid() } {
            return Err(StorageError::InvalidMetadata(
                "disk root must be owned by the daemon effective user".into(),
            ));
        }
        Ok(Self { path: canonical })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Derive an overlay filename from the logical instance ID.
    pub fn overlay_path(&self, instance_id: InstanceId) -> PathBuf {
        self.path.join(format!("{}.qcow2", instance_id))
    }

    /// Verify a journaled path is the service-derived path for this instance.
    pub fn validate_overlay_path(
        &self,
        instance_id: InstanceId,
        candidate: &Path,
    ) -> Result<(), StorageError> {
        if candidate != self.overlay_path(instance_id) {
            return Err(StorageError::InvalidMetadata(
                "overlay path is outside the managed instance disk namespace".into(),
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, os::unix::fs::PermissionsExt};
    use uuid::Uuid;

    fn unique_root() -> PathBuf {
        std::env::temp_dir().join(format!("vectolith-managed-root-{}", Uuid::new_v4()))
    }

    #[test]
    fn creates_private_root_and_derives_instance_paths() {
        let root_path = unique_root();
        let root = ManagedDiskRoot::open(&root_path).unwrap();
        assert_eq!(
            fs::metadata(root.path()).unwrap().permissions().mode() & 0o777,
            0o700
        );
        let instance = InstanceId::new();
        let expected = root.path().join(format!("{}.qcow2", instance));
        assert_eq!(root.overlay_path(instance), expected);
        assert!(root.validate_overlay_path(instance, &expected).is_ok());
        assert!(
            root.validate_overlay_path(instance, Path::new("/tmp/attacker.qcow2"))
                .is_err()
        );
        fs::remove_dir(root_path).unwrap();
    }

    #[test]
    fn rejects_symbolic_link_root() {
        let target = unique_root();
        let link = unique_root();
        fs::create_dir(&target).unwrap();
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert!(ManagedDiskRoot::open(&link).is_err());
        fs::remove_file(link).unwrap();
        fs::remove_dir(target).unwrap();
    }

    #[test]
    fn rejects_existing_root_with_group_or_other_permissions() {
        let root_path = unique_root();
        fs::create_dir(&root_path).unwrap();
        fs::set_permissions(&root_path, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(ManagedDiskRoot::open(&root_path).is_err());
        fs::remove_dir(root_path).unwrap();
    }
}

/// Canonical, service-private directory holding durable workspace volumes.
///
/// Each volume lives in its own 0700 subdirectory and is addressed only by the
/// service-derived path for its logical ID, so a journaled or client-supplied
/// path can never reach outside the volume namespace.
#[derive(Debug, Clone)]
pub struct ManagedVolumeRoot {
    path: PathBuf,
}

impl ManagedVolumeRoot {
    pub fn open(path: impl AsRef<Path>) -> Result<Self, StorageError> {
        let root = ManagedDiskRoot::open(path)?;
        Ok(Self {
            path: root.path().to_path_buf(),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Private per-volume directory, created 0700 on first use.
    pub fn volume_dir(&self, volume_id: VolumeId) -> Result<PathBuf, StorageError> {
        let dir = self.path.join(volume_id.to_string());
        match fs::symlink_metadata(&dir) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                return Err(StorageError::InvalidMetadata(
                    "volume directory must not be a symbolic link".into(),
                ));
            }
            Ok(metadata) if !metadata.file_type().is_dir() => {
                return Err(StorageError::InvalidMetadata(
                    "volume path is not a directory".into(),
                ));
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                DirBuilder::new()
                    .mode(0o700)
                    .create(&dir)
                    .map_err(|error| {
                        StorageError::InvalidMetadata(format!(
                            "cannot create private volume directory: {error}"
                        ))
                    })?;
            }
            Err(error) => return Err(StorageError::InvalidMetadata(error.to_string())),
        }
        let canonical = dir
            .canonicalize()
            .map_err(|error| StorageError::InvalidMetadata(error.to_string()))?;
        if !canonical.starts_with(&self.path) {
            return Err(StorageError::InvalidMetadata(
                "volume directory escaped the managed volume root".into(),
            ));
        }
        Ok(canonical)
    }

    /// Service-derived disk path for a volume.
    pub fn disk_path(&self, volume_id: VolumeId) -> Result<PathBuf, StorageError> {
        Ok(self.volume_dir(volume_id)?.join("disk.qcow2"))
    }

    /// Verify a journaled disk path is the service-derived path for this volume.
    pub fn validate_disk_path(
        &self,
        volume_id: VolumeId,
        candidate: &Path,
    ) -> Result<(), StorageError> {
        if candidate != self.path.join(volume_id.to_string()).join("disk.qcow2") {
            return Err(StorageError::InvalidMetadata(
                "disk path is outside the managed volume namespace".into(),
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod volume_tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use uuid::Uuid;

    fn unique_root() -> PathBuf {
        std::env::temp_dir().join(format!("vectolith-volumes-{}", Uuid::new_v4()))
    }

    #[test]
    fn derives_private_volume_paths_and_rejects_escapes() {
        let root = ManagedVolumeRoot::open(unique_root()).unwrap();
        let id = VolumeId::new();
        let disk = root.disk_path(id).unwrap();
        assert_eq!(disk.file_name().unwrap(), "disk.qcow2");
        assert!(disk.starts_with(root.path()));
        let mode = fs::metadata(disk.parent().unwrap())
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o700);
        root.validate_disk_path(id, &disk).unwrap();
        assert!(
            root.validate_disk_path(id, &root.path().join("other").join("disk.qcow2"))
                .is_err()
        );
    }
}
