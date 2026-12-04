//! Linux cgroup v2 resource-control primitives for one QEMU instance.
//!
//! Callers must supply a service-owned, delegated cgroup v2 subtree. This
//! module never creates or modifies the global cgroup hierarchy.

use anyhow::{Context, Result, bail};
use std::{
    fs,
    path::{Path, PathBuf},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CgroupLimits {
    pub memory_max_bytes: u64,
    pub cpu_quota_micros: u64,
    pub cpu_period_micros: u64,
    pub pids_max: u64,
}

/// Smallest memory limit accepted for an instance cgroup. A guest cannot make
/// progress below this, and the kernel would accept values that only fail later
/// inside QEMU, so the floor is enforced here instead.
pub const MIN_MEMORY_MAX_BYTES: u64 = 64 * 1024 * 1024;

/// Smallest pids limit accepted: a QEMU instance plus its vCPU threads cannot
/// run with fewer tasks than this.
pub const MIN_PIDS_MAX: u64 = 8;

impl CgroupLimits {
    pub fn validate(self) -> Result<Self> {
        if self.memory_max_bytes < MIN_MEMORY_MAX_BYTES {
            bail!(
                "memory.max must be at least {MIN_MEMORY_MAX_BYTES} bytes, got {}",
                self.memory_max_bytes
            );
        }
        if self.pids_max < MIN_PIDS_MAX {
            bail!(
                "pids.max must be at least {MIN_PIDS_MAX}, got {}",
                self.pids_max
            );
        }
        if self.cpu_quota_micros == 0 || self.cpu_period_micros == 0 {
            bail!("cpu quota and period must both be non-zero");
        }
        if self.cpu_quota_micros > self.cpu_period_micros.saturating_mul(1024) {
            bail!("cpu quota exceeds 1024 CPUs worth of period budget");
        }
        Ok(self)
    }
}

#[derive(Debug, Clone)]
pub struct InstanceCgroup {
    path: PathBuf,
}

pub fn validate_delegated_root(root: &Path) -> Result<PathBuf> {
    let root = root
        .canonicalize()
        .context("canonicalizing delegated cgroup v2 root")?;
    if !root.is_dir() {
        bail!("delegated cgroup root is not a directory");
    }
    let available = read_control(&root, "cgroup.controllers")?;
    let enabled = read_control(&root, "cgroup.subtree_control")?;
    for controller in ["cpu", "memory", "pids"] {
        if !available
            .split_whitespace()
            .any(|value| value == controller)
        {
            bail!("cgroup v2 controller is unavailable: {controller}");
        }
        if !enabled
            .split_whitespace()
            .any(|value| value.trim_start_matches('+') == controller)
        {
            bail!("cgroup v2 controller is not enabled in delegated subtree: {controller}");
        }
    }
    Ok(root)
}

impl InstanceCgroup {
    /// Create a per-instance cgroup below an already delegated cgroup v2 root.
    /// The identifier must be a canonical UUID to prevent path traversal.
    pub fn create(root: &Path, instance_id: &str, limits: CgroupLimits) -> Result<Self> {
        let limits = limits.validate()?;
        let parsed =
            uuid::Uuid::parse_str(instance_id).context("instance cgroup ID must be a UUID")?;
        if parsed.to_string() != instance_id.to_ascii_lowercase() {
            bail!("instance cgroup ID must use canonical UUID form");
        }
        let root = root
            .canonicalize()
            .context("canonicalizing delegated cgroup root")?;
        let path = root.join(parsed.to_string());
        fs::create_dir(&path).context("creating instance cgroup")?;
        let result = (|| -> Result<()> {
            write_control(&path, "memory.max", &limits.memory_max_bytes.to_string())?;
            write_control(
                &path,
                "cpu.max",
                &format!("{} {}", limits.cpu_quota_micros, limits.cpu_period_micros),
            )?;
            write_control(&path, "pids.max", &limits.pids_max.to_string())?;
            Ok(())
        })();
        if let Err(error) = result {
            let _ = fs::remove_dir(&path);
            return Err(error).context("configuring instance cgroup");
        }
        Ok(Self { path })
    }

    /// Move a verified QEMU process into this cgroup. The caller must ensure
    /// that the PID belongs to the expected QEMU instance.
    pub fn attach_pid(&self, pid: u32) -> Result<()> {
        if pid == 0 {
            bail!("PID zero cannot be attached to an instance cgroup");
        }
        write_control(&self.path, "cgroup.procs", &pid.to_string())
            .context("attaching QEMU process to instance cgroup")
    }

    pub fn memory_current_bytes(&self) -> Result<u64> {
        read_control(&self.path, "memory.current")?
            .parse()
            .context("parsing cgroup memory.current")
    }

    pub fn cpu_usage_usec(&self) -> Result<u64> {
        let stat = fs::read_to_string(self.path.join("cpu.stat"))?;
        stat.lines()
            .find_map(|line| {
                let mut fields = line.split_whitespace();
                (fields.next()? == "usage_usec")
                    .then(|| fields.next()?.parse().ok())
                    .flatten()
            })
            .context("cgroup cpu.stat has no valid usage_usec")
    }

    /// Request kernel-mediated termination of all processes in the cgroup.
    pub fn kill(&self) -> Result<()> {
        write_control(&self.path, "cgroup.kill", "1").context("terminating instance cgroup")
    }

    /// Remove only an empty cgroup. The kernel rejects removal while tasks or
    /// child cgroups remain, preventing accidental recursive cleanup.
    pub fn remove(self) -> Result<()> {
        fs::remove_dir(&self.path).context("removing empty instance cgroup")
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

fn write_control(directory: &Path, name: &str, value: &str) -> Result<()> {
    let path = directory.join(name);
    fs::write(&path, value).with_context(|| format!("writing cgroup control {}", path.display()))
}

fn read_control(directory: &Path, name: &str) -> Result<String> {
    let path = directory.join(name);
    fs::read_to_string(&path).with_context(|| format!("reading cgroup control {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_invalid_resource_limits() {
        assert!(
            CgroupLimits {
                memory_max_bytes: 0,
                cpu_quota_micros: 100_000,
                cpu_period_micros: 100_000,
                pids_max: 100,
            }
            .validate()
            .is_err()
        );
        assert!(
            CgroupLimits {
                memory_max_bytes: 1024,
                cpu_quota_micros: 200_000,
                cpu_period_micros: 100_000,
                pids_max: 100,
            }
            .validate()
            .is_err()
        );
    }

    #[test]
    fn rejects_non_uuid_instance_paths_before_touching_filesystem() {
        let result = InstanceCgroup::create(
            Path::new("/nonexistent"),
            "../escape",
            CgroupLimits {
                memory_max_bytes: 1024,
                cpu_quota_micros: 100_000,
                cpu_period_micros: 100_000,
                pids_max: 100,
            },
        );
        assert!(result.is_err());
    }
}
