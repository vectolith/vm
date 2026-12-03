use serde::Deserialize;
use std::{
    path::{Path, PathBuf},
    process::Command,
};
use thiserror::Error;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiskInfo {
    pub path: PathBuf,
    pub format: String,
    pub virtual_size_bytes: u64,
    pub actual_size_bytes: Option<u64>,
}

#[derive(Debug, Error)]
pub enum StorageError {
    #[error("disk path must be absolute")]
    RelativePath,
    #[error("disk already exists: {0}")]
    AlreadyExists(PathBuf),
    #[error("disk parent directory does not exist: {0}")]
    ParentMissing(PathBuf),
    #[error("virtual disk size must be greater than zero")]
    InvalidSize,
    #[error("only QCOW2 images are supported")]
    UnsupportedFormat,
    #[error("qemu-img is unavailable or failed: {0}")]
    QemuImg(String),
    #[error("qemu-img returned invalid image metadata: {0}")]
    InvalidMetadata(String),
}

#[derive(Debug, Deserialize)]
struct QemuImgInfo {
    format: String,
    #[serde(rename = "virtual-size")]
    virtual_size: u64,
    #[serde(rename = "actual-size")]
    actual_size: Option<u64>,
}

/// Create a new QCOW2 image. Existing paths are never overwritten.
pub fn create_qcow2(path: &Path, virtual_size_bytes: u64) -> Result<DiskInfo, StorageError> {
    if !path.is_absolute() {
        return Err(StorageError::RelativePath);
    }
    if virtual_size_bytes == 0 {
        return Err(StorageError::InvalidSize);
    }
    if path.exists() {
        return Err(StorageError::AlreadyExists(path.to_path_buf()));
    }
    let parent = path.parent().filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("/"));
    if !parent.is_dir() {
        return Err(StorageError::ParentMissing(parent.to_path_buf()));
    }

    let output = Command::new("qemu-img")
        .arg("create")
        .arg("-f").arg("qcow2")
        .arg("-o").arg("compat=1.1")
        .arg(path)
        .arg(virtual_size_bytes.to_string())
        .output()
        .map_err(|e| StorageError::QemuImg(e.to_string()))?;

    if !output.status.success() {
        return Err(StorageError::QemuImg(
            String::from_utf8_lossy(&output.stderr).trim().to_owned()
        ));
    }
    inspect(path)
}

/// Inspect a disk image using qemu-img's machine-readable JSON output.
pub fn inspect(path: &Path) -> Result<DiskInfo, StorageError> {
    if !path.is_absolute() {
        return Err(StorageError::RelativePath);
    }
    let output = Command::new("qemu-img")
        .arg("info")
        .arg("--output=json")
        .arg(path)
        .output()
        .map_err(|e| StorageError::QemuImg(e.to_string()))?;

    if !output.status.success() {
        return Err(StorageError::QemuImg(
            String::from_utf8_lossy(&output.stderr).trim().to_owned()
        ));
    }
    let info: QemuImgInfo = serde_json::from_slice(&output.stdout)
        .map_err(|e| StorageError::InvalidMetadata(e.to_string()))?;
    if info.format != "qcow2" {
        return Err(StorageError::UnsupportedFormat);
    }
    if info.virtual_size == 0 {
        return Err(StorageError::InvalidMetadata("virtual-size is zero".into()));
    }

    Ok(DiskInfo {
        path: path.to_path_buf(),
        format: info.format,
        virtual_size_bytes: info.virtual_size,
        actual_size_bytes: info.actual_size,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_relative_paths_before_invoking_qemu_img() {
        assert!(matches!(
            inspect(Path::new("relative.qcow2")),
            Err(StorageError::RelativePath)
        ));
    }

    #[test]
    fn rejects_zero_sized_images_before_invoking_qemu_img() {
        assert!(matches!(
            create_qcow2(Path::new("/tmp/zero.qcow2"), 0),
            Err(StorageError::InvalidSize)
        ));
    }

    #[test]
    fn rejects_existing_targets_before_invoking_qemu_img() {
        let path = std::env::temp_dir().join(format!("vectolith-existing-{}.qcow2", std::process::id()));
        std::fs::write(&path, b"do not overwrite").unwrap();
        assert!(matches!(
            create_qcow2(&path, 1024),
            Err(StorageError::AlreadyExists(_))
        ));
        std::fs::remove_file(path).unwrap();
    }
}
