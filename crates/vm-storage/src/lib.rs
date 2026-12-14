mod managed_root;
pub use managed_root::{ManagedDiskRoot, ManagedVolumeRoot};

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

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiskSnapshot {
    pub id: String,
    pub name: String,
    pub vm_state_size: u64,
    pub date: String,
    pub vm_clock: String,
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
    #[error("snapshot name must be 1-64 ASCII letters, digits, '-' or '_'")]
    InvalidSnapshotName,
    #[error("qemu-img is unavailable or failed: {0}; install the qemu-utils package")]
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

fn run_qemu_img(args: &[&std::ffi::OsStr]) -> Result<std::process::Output, StorageError> {
    let output = Command::new("qemu-img")
        .args(args)
        .output()
        .map_err(|e| StorageError::QemuImg(e.to_string()))?;
    if !output.status.success() {
        return Err(StorageError::QemuImg(
            String::from_utf8_lossy(&output.stderr).trim().to_owned(),
        ));
    }
    Ok(output)
}

fn validate_disk_path(path: &Path) -> Result<(), StorageError> {
    if !path.is_absolute() {
        return Err(StorageError::RelativePath);
    }
    Ok(())
}

fn validate_snapshot_name(name: &str) -> Result<(), StorageError> {
    if name.is_empty()
        || name.len() > 64
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err(StorageError::InvalidSnapshotName);
    }
    Ok(())
}

/// Create a new QCOW2 image. Existing paths are never overwritten.
pub fn create_qcow2(path: &Path, virtual_size_bytes: u64) -> Result<DiskInfo, StorageError> {
    validate_disk_path(path)?;
    if virtual_size_bytes == 0 {
        return Err(StorageError::InvalidSize);
    }
    if path.exists() {
        return Err(StorageError::AlreadyExists(path.to_path_buf()));
    }
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("/"));
    if !parent.is_dir() {
        return Err(StorageError::ParentMissing(parent.to_path_buf()));
    }

    let size = format!("{virtual_size_bytes}");
    let output = Command::new("qemu-img")
        .arg("create")
        .arg("-f")
        .arg("qcow2")
        .arg("-o")
        .arg("compat=1.1")
        .arg(path)
        .arg(size)
        .output()
        .map_err(|e| StorageError::QemuImg(e.to_string()))?;
    if !output.status.success() {
        return Err(StorageError::QemuImg(
            String::from_utf8_lossy(&output.stderr).trim().to_owned(),
        ));
    }
    inspect(path)
}

/// Create a writable QCOW2 overlay over an existing QCOW2 backing image.
///
/// The backing image is canonicalized before use and must already be a regular
/// file. The target must be a new path in an existing directory; this function
/// never modifies the backing image or overwrites an existing target.
pub fn create_qcow2_overlay(backing_image: &Path, target: &Path) -> Result<DiskInfo, StorageError> {
    validate_disk_path(backing_image)?;
    validate_disk_path(target)?;
    if !backing_image.is_file() {
        return Err(StorageError::InvalidMetadata(format!(
            "backing image does not exist or is not a regular file: {}",
            backing_image.display()
        )));
    }
    let backing = backing_image
        .canonicalize()
        .map_err(|error| StorageError::InvalidMetadata(error.to_string()))?;
    let backing_info = inspect(&backing)?;
    if backing_info.format != "qcow2" {
        return Err(StorageError::UnsupportedFormat);
    }
    if target.exists() {
        return Err(StorageError::AlreadyExists(target.to_path_buf()));
    }
    let parent = target
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("/"));
    if !parent.is_dir() {
        return Err(StorageError::ParentMissing(parent.to_path_buf()));
    }
    let canonical_parent = parent
        .canonicalize()
        .map_err(|error| StorageError::InvalidMetadata(error.to_string()))?;
    let file_name = target
        .file_name()
        .ok_or_else(|| StorageError::InvalidMetadata("overlay target must name a file".into()))?;
    let canonical_target = canonical_parent.join(file_name);
    if canonical_target == backing {
        return Err(StorageError::InvalidMetadata(
            "overlay target cannot be the backing image".into(),
        ));
    }

    let output = Command::new("qemu-img")
        .arg("create")
        .arg("-f")
        .arg("qcow2")
        .arg("-F")
        .arg("qcow2")
        .arg("-b")
        .arg(&backing)
        .arg("-o")
        .arg("compat=1.1")
        .arg(&canonical_target)
        .output()
        .map_err(|error| StorageError::QemuImg(error.to_string()))?;
    if !output.status.success() {
        return Err(StorageError::QemuImg(
            String::from_utf8_lossy(&output.stderr).trim().to_owned(),
        ));
    }
    inspect(&canonical_target)
}

/// Create a writable QCOW2 overlay with an explicit guest-visible capacity.
pub fn create_qcow2_overlay_with_capacity(
    backing_image: &Path,
    target: &Path,
    capacity_bytes: u64,
) -> Result<DiskInfo, StorageError> {
    validate_disk_path(backing_image)?;
    validate_disk_path(target)?;
    if capacity_bytes == 0 {
        return Err(StorageError::InvalidSize);
    }
    if !backing_image.is_file() {
        return Err(StorageError::InvalidMetadata(format!(
            "backing image does not exist or is not a regular file: {}",
            backing_image.display()
        )));
    }
    let backing = backing_image
        .canonicalize()
        .map_err(|error| StorageError::InvalidMetadata(error.to_string()))?;
    let backing_info = inspect(&backing)?;
    if backing_info.format != "qcow2" {
        return Err(StorageError::UnsupportedFormat);
    }
    if capacity_bytes < backing_info.virtual_size_bytes {
        return Err(StorageError::InvalidSize);
    }
    if target.exists() {
        return Err(StorageError::AlreadyExists(target.to_path_buf()));
    }
    let parent = target
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("/"));
    if !parent.is_dir() {
        return Err(StorageError::ParentMissing(parent.to_path_buf()));
    }
    let canonical_parent = parent
        .canonicalize()
        .map_err(|error| StorageError::InvalidMetadata(error.to_string()))?;
    let file_name = target
        .file_name()
        .ok_or_else(|| StorageError::InvalidMetadata("overlay target must name a file".into()))?;
    let canonical_target = canonical_parent.join(file_name);
    if canonical_target == backing {
        return Err(StorageError::InvalidMetadata(
            "overlay target cannot be the backing image".into(),
        ));
    }
    let options = format!("compat=1.1,size={capacity_bytes}");
    let output = Command::new("qemu-img")
        .arg("create")
        .arg("-f")
        .arg("qcow2")
        .arg("-F")
        .arg("qcow2")
        .arg("-b")
        .arg(&backing)
        .arg("-o")
        .arg(options)
        .arg(&canonical_target)
        .output()
        .map_err(|error| StorageError::QemuImg(error.to_string()))?;
    if !output.status.success() {
        return Err(StorageError::QemuImg(
            String::from_utf8_lossy(&output.stderr).trim().to_owned(),
        ));
    }
    let created = inspect(&canonical_target)?;
    if created.virtual_size_bytes != capacity_bytes {
        return Err(StorageError::InvalidMetadata(format!(
            "overlay virtual size {} does not match requested capacity {}",
            created.virtual_size_bytes, capacity_bytes
        )));
    }
    Ok(created)
}

/// Verify that an overlay is QCOW2, has the requested virtual capacity,
/// and references exactly the expected canonical backing image.
pub fn verify_qcow2_overlay(
    overlay: &Path,
    expected_backing: &Path,
    expected_capacity_bytes: u64,
) -> Result<DiskInfo, StorageError> {
    validate_disk_path(overlay)?;
    validate_disk_path(expected_backing)?;
    if expected_capacity_bytes == 0 {
        return Err(StorageError::InvalidSize);
    }
    let overlay = overlay
        .canonicalize()
        .map_err(|error| StorageError::InvalidMetadata(error.to_string()))?;
    let backing = expected_backing
        .canonicalize()
        .map_err(|error| StorageError::InvalidMetadata(error.to_string()))?;
    let output = Command::new("qemu-img")
        .arg("info")
        .arg("--output=json")
        .arg(&overlay)
        .output()
        .map_err(|error| StorageError::QemuImg(error.to_string()))?;
    if !output.status.success() {
        return Err(StorageError::QemuImg(
            String::from_utf8_lossy(&output.stderr).trim().to_owned(),
        ));
    }
    let value: serde_json::Value = serde_json::from_slice(&output.stdout)
        .map_err(|error| StorageError::InvalidMetadata(error.to_string()))?;
    if value.get("format").and_then(serde_json::Value::as_str) != Some("qcow2") {
        return Err(StorageError::UnsupportedFormat);
    }
    let capacity = value
        .get("virtual-size")
        .and_then(serde_json::Value::as_u64)
        .ok_or_else(|| StorageError::InvalidMetadata("overlay virtual-size is missing".into()))?;
    if capacity != expected_capacity_bytes {
        return Err(StorageError::InvalidMetadata(format!(
            "overlay virtual size {capacity} does not match requested capacity {expected_capacity_bytes}"
        )));
    }
    let reported_backing = value
        .get("full-backing-filename")
        .or_else(|| value.get("backing-filename"))
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| {
            StorageError::InvalidMetadata("overlay backing filename is missing".into())
        })?;
    let reported_backing = Path::new(reported_backing);
    let reported_backing = if reported_backing.is_absolute() {
        reported_backing.to_path_buf()
    } else {
        overlay
            .parent()
            .unwrap_or_else(|| Path::new("/"))
            .join(reported_backing)
    }
    .canonicalize()
    .map_err(|error| StorageError::InvalidMetadata(error.to_string()))?;
    if reported_backing != backing {
        return Err(StorageError::InvalidMetadata(format!(
            "overlay backing image {} does not match expected {}",
            reported_backing.display(),
            backing.display()
        )));
    }
    inspect(&overlay)
}

/// Grow a QCOW2 image while it is offline. Shrinking is deliberately refused.
pub fn resize_qcow2(path: &Path, new_size_bytes: u64) -> Result<DiskInfo, StorageError> {
    validate_disk_path(path)?;
    if new_size_bytes == 0 {
        return Err(StorageError::InvalidSize);
    }
    let current = inspect(path)?;
    if new_size_bytes < current.virtual_size_bytes {
        return Err(StorageError::InvalidMetadata(
            "disk shrinking is not supported; requested size is smaller than current capacity"
                .into(),
        ));
    }
    let output = Command::new("qemu-img")
        .arg("resize")
        .arg(path)
        .arg(new_size_bytes.to_string())
        .output()
        .map_err(|error| StorageError::QemuImg(error.to_string()))?;
    if !output.status.success() {
        return Err(StorageError::QemuImg(
            String::from_utf8_lossy(&output.stderr).trim().to_owned(),
        ));
    }
    let resized = inspect(path)?;
    if resized.virtual_size_bytes != new_size_bytes {
        return Err(StorageError::InvalidMetadata(format!(
            "resized virtual capacity {} does not match requested {}",
            resized.virtual_size_bytes, new_size_bytes
        )));
    }
    Ok(resized)
}

/// Inspect a disk image using qemu-img's machine-readable JSON output.
pub fn inspect(path: &Path) -> Result<DiskInfo, StorageError> {
    validate_disk_path(path)?;
    let output = Command::new("qemu-img")
        .arg("info")
        .arg("--output=json")
        .arg(path)
        .output()
        .map_err(|e| StorageError::QemuImg(e.to_string()))?;
    if !output.status.success() {
        return Err(StorageError::QemuImg(
            String::from_utf8_lossy(&output.stderr).trim().to_owned(),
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

/// Run a read-only QCOW2 consistency check. This never repairs or modifies the image.
pub fn check(path: &Path) -> Result<(), StorageError> {
    inspect(path)?;
    run_qemu_img(&[
        std::ffi::OsStr::new("check"),
        std::ffi::OsStr::new("-f"),
        std::ffi::OsStr::new("qcow2"),
        path.as_os_str(),
    ])?;
    Ok(())
}

/// Create an internal QCOW2 snapshot. The VM must be fully stopped first.
pub fn create_snapshot(path: &Path, name: &str) -> Result<(), StorageError> {
    validate_disk_path(path)?;
    validate_snapshot_name(name)?;
    inspect(path)?;
    run_qemu_img(&[
        std::ffi::OsStr::new("snapshot"),
        std::ffi::OsStr::new("-c"),
        std::ffi::OsStr::new(name),
        path.as_os_str(),
    ])?;
    Ok(())
}

/// List internal QCOW2 snapshots. The VM may remain stopped or running for listing.
pub fn list_snapshots(path: &Path) -> Result<Vec<DiskSnapshot>, StorageError> {
    validate_disk_path(path)?;
    inspect(path)?;
    let output = run_qemu_img(&[
        std::ffi::OsStr::new("snapshot"),
        std::ffi::OsStr::new("-l"),
        path.as_os_str(),
    ])?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut snapshots = Vec::new();
    let mut rows = stdout
        .lines()
        .skip_while(|line| !line.trim_start().starts_with("ID"))
        .skip(1);
    for line in &mut rows {
        let columns: Vec<&str> = line.split_whitespace().collect();
        if columns.len() < 5 || !columns[0].bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        snapshots.push(DiskSnapshot {
            id: columns[0].to_owned(),
            name: columns[1].to_owned(),
            vm_state_size: columns[2].parse().unwrap_or(0),
            date: columns[3].to_owned(),
            vm_clock: columns[4..].join(" "),
        });
    }
    Ok(snapshots)
}

/// Restore an internal snapshot. This rewinds disk contents; the VM must be stopped.
pub fn restore_snapshot(path: &Path, name: &str) -> Result<(), StorageError> {
    validate_disk_path(path)?;
    validate_snapshot_name(name)?;
    inspect(path)?;
    run_qemu_img(&[
        std::ffi::OsStr::new("snapshot"),
        std::ffi::OsStr::new("-a"),
        std::ffi::OsStr::new(name),
        path.as_os_str(),
    ])?;
    Ok(())
}

/// Delete an internal snapshot. The VM must be stopped.
pub fn delete_snapshot(path: &Path, name: &str) -> Result<(), StorageError> {
    validate_disk_path(path)?;
    validate_snapshot_name(name)?;
    inspect(path)?;
    run_qemu_img(&[
        std::ffi::OsStr::new("snapshot"),
        std::ffi::OsStr::new("-d"),
        std::ffi::OsStr::new(name),
        path.as_os_str(),
    ])?;
    Ok(())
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
        let path =
            std::env::temp_dir().join(format!("vectolith-existing-{}.qcow2", std::process::id()));
        std::fs::write(&path, b"do not overwrite").unwrap();
        assert!(matches!(
            create_qcow2(&path, 1024),
            Err(StorageError::AlreadyExists(_))
        ));
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn overlay_rejects_relative_paths_before_invoking_qemu_img() {
        assert!(matches!(
            create_qcow2_overlay(
                Path::new("relative-base.qcow2"),
                Path::new("/tmp/overlay.qcow2")
            ),
            Err(StorageError::RelativePath)
        ));
        assert!(matches!(
            create_qcow2_overlay(
                Path::new("/tmp/base.qcow2"),
                Path::new("relative-overlay.qcow2")
            ),
            Err(StorageError::RelativePath)
        ));
    }

    #[test]
    fn overlay_rejects_missing_backing_image_before_invoking_qemu_img() {
        let missing = std::env::temp_dir().join(format!(
            "vectolith-missing-base-{}.qcow2",
            std::process::id()
        ));
        let target =
            std::env::temp_dir().join(format!("vectolith-overlay-{}.qcow2", std::process::id()));
        assert!(matches!(
            create_qcow2_overlay(&missing, &target),
            Err(StorageError::InvalidMetadata(_))
        ));
    }

    #[test]
    fn capacity_overlay_rejects_invalid_inputs_before_qemu_img() {
        assert!(matches!(
            create_qcow2_overlay_with_capacity(
                Path::new("base.qcow2"),
                Path::new("/tmp/overlay.qcow2"),
                1024
            ),
            Err(StorageError::RelativePath)
        ));
        assert!(matches!(
            create_qcow2_overlay_with_capacity(
                Path::new("/tmp/base.qcow2"),
                Path::new("/tmp/overlay.qcow2"),
                0
            ),
            Err(StorageError::InvalidSize)
        ));
    }

    #[test]
    fn validates_snapshot_names_without_external_commands() {
        assert!(validate_snapshot_name("before-upgrade_01").is_ok());
        assert!(matches!(
            validate_snapshot_name(""),
            Err(StorageError::InvalidSnapshotName)
        ));
        assert!(matches!(
            validate_snapshot_name("../unsafe"),
            Err(StorageError::InvalidSnapshotName)
        ));
        assert!(matches!(
            validate_snapshot_name("name with spaces"),
            Err(StorageError::InvalidSnapshotName)
        ));
    }
}
