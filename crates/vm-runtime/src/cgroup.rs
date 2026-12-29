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

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CgroupMemoryEvents {
    pub low: u64,
    pub high: u64,
    pub max: u64,
    pub oom: u64,
    pub oom_kill: u64,
    pub oom_group_kill: u64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CgroupCpuStats {
    pub usage_usec: u64,
    pub user_usec: u64,
    pub system_usec: u64,
    pub nr_periods: u64,
    pub nr_throttled: u64,
    pub throttled_usec: u64,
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

/// Name of the leaf cgroup that holds the daemon own process.
///
/// cgroup v2 refuses ordinary processes in a cgroup that has controllers
/// enabled for its children, so the daemon cannot live in the delegated root
/// alongside the instance cgroups it creates.
pub const DAEMON_CGROUP_NAME: &str = "vmd";

/// Verify that the daemon runs inside the delegated subtree, one level below
/// its root.
///
/// cgroup v2 needs two things from the daemon before QEMU can be limited: it
/// may not sit in the delegated root itself (that cgroup enables controllers
/// for its children, so it cannot hold processes), and it needs write access
/// to its own cgroup, which is the source of every instance migration. Both
/// hold only when the service is started in a leaf below the root, the way a
/// systemd slice with delegation does it. Checked at startup so a
/// misconfigured deployment fails immediately instead of at QEMU spawn time.
pub fn require_leaf_placement(root: &Path) -> Result<PathBuf> {
    let canonical = root
        .canonicalize()
        .context("canonicalizing delegated cgroup v2 root")?;
    let root_suffix = canonical
        .strip_prefix("/sys/fs/cgroup")
        .map(|path| path.to_string_lossy().trim_matches('/').to_string())
        .unwrap_or_default();
    let membership = fs::read_to_string("/proc/self/cgroup")
        .context("reading the daemon cgroup membership from /proc/self/cgroup")?;
    let current = membership
        .lines()
        .find_map(|line| line.strip_prefix("0::"))
        .map(|path| path.trim().to_string())
        .ok_or_else(|| anyhow::anyhow!("no cgroup v2 membership entry in /proc/self/cgroup"))?;
    if root_suffix.is_empty() {
        bail!(
            "delegated cgroup root {} is the cgroup v2 mount itself; point VECTOLITH_VM_CGROUP_ROOT at a delegated child",
            canonical.display()
        );
    }
    let current = current.trim_matches('/').to_string();
    let inside = current
        .strip_prefix(&root_suffix)
        .is_some_and(|rest| rest.starts_with('/'));
    if !inside {
        bail!(
            "the daemon runs in cgroup /{} but the delegated subtree is /{}, so it cannot migrate QEMU into instance cgroups; start it inside a leaf of the subtree",
            current,
            root_suffix
        );
    }
    Ok(canonical)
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
        match fs::create_dir(&path) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                let metadata =
                    fs::symlink_metadata(&path).context("inspecting existing instance cgroup")?;
                if !metadata.is_dir() || metadata.file_type().is_symlink() {
                    bail!("existing instance cgroup path is not a real directory");
                }
                let tasks = read_control(&path, "cgroup.procs")?;
                if !tasks.trim().is_empty() {
                    bail!(
                        "existing instance cgroup still contains processes; refusing to reconfigure it"
                    );
                }
            }
            Err(error) => return Err(error).context("creating instance cgroup"),
        }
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
            return Err(error).context("configuring instance cgroup");
        }
        Ok(Self { path })
    }

    /// Open an existing instance cgroup without changing its controls.
    /// The UUID and real-directory checks prevent path traversal and symlink use.
    pub fn open_existing(root: &Path, instance_id: &str) -> Result<Self> {
        let parsed =
            uuid::Uuid::parse_str(instance_id).context("instance cgroup ID must be a UUID")?;
        if parsed.to_string() != instance_id.to_ascii_lowercase() {
            bail!("instance cgroup ID must use canonical UUID form");
        }
        let root = root
            .canonicalize()
            .context("canonicalizing delegated cgroup root")?;
        let path = root.join(parsed.to_string());
        let metadata = fs::symlink_metadata(&path).context("inspecting instance cgroup")?;
        if !metadata.is_dir() || metadata.file_type().is_symlink() {
            bail!("instance cgroup path is not a real directory");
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

    /// Confirm that a process is currently a member of this instance cgroup.
    pub fn contains_pid(&self, pid: u32) -> Result<bool> {
        if pid == 0 {
            bail!("PID zero is not a valid instance process");
        }
        let processes = read_control(&self.path, "cgroup.procs")?;
        Ok(processes
            .lines()
            .any(|line| line.trim().parse::<u32>().ok() == Some(pid)))
    }

    /// Read back the kernel-enforced ceilings for recovery verification.
    pub fn limits(&self) -> Result<CgroupLimits> {
        let memory_max_bytes = read_control(&self.path, "memory.max")?
            .trim()
            .parse()
            .context("parsing cgroup memory.max")?;
        let cpu = read_control(&self.path, "cpu.max")?;
        let mut cpu_fields = cpu.split_whitespace();
        let cpu_quota_micros = cpu_fields
            .next()
            .context("missing cpu.max quota")?
            .parse()
            .context("parsing cpu.max quota")?;
        let cpu_period_micros = cpu_fields
            .next()
            .context("missing cpu.max period")?
            .parse()
            .context("parsing cpu.max period")?;
        if cpu_fields.next().is_some() {
            bail!("unexpected fields in cgroup cpu.max");
        }
        let pids_max = read_control(&self.path, "pids.max")?
            .trim()
            .parse()
            .context("parsing cgroup pids.max")?;
        CgroupLimits {
            memory_max_bytes,
            cpu_quota_micros,
            cpu_period_micros,
            pids_max,
        }
        .validate()
    }

    /// True only when the kernel reports no processes in this cgroup.
    pub fn is_empty(&self) -> Result<bool> {
        Ok(read_control(&self.path, "cgroup.procs")?.trim().is_empty())
    }

    pub fn memory_current_bytes(&self) -> Result<u64> {
        read_control(&self.path, "memory.current")?
            .parse()
            .context("parsing cgroup memory.current")
    }

    /// Read kernel memory pressure and OOM counters for this instance.
    pub fn memory_events(&self) -> Result<CgroupMemoryEvents> {
        let content = read_control(&self.path, "memory.events")?;
        let mut events = CgroupMemoryEvents::default();
        for line in content.lines() {
            let mut fields = line.split_whitespace();
            let key = fields.next().context("memory.events key is missing")?;
            let value: u64 = fields
                .next()
                .context("memory.events value is missing")?
                .parse()
                .with_context(|| format!("parsing memory.events {key}"))?;
            if fields.next().is_some() {
                bail!("unexpected fields in memory.events");
            }
            match key {
                "low" => events.low = value,
                "high" => events.high = value,
                "max" => events.max = value,
                "oom" => events.oom = value,
                "oom_kill" => events.oom_kill = value,
                "oom_group_kill" => events.oom_group_kill = value,
                _ => {}
            }
        }
        Ok(events)
    }

    /// Read CPU usage and throttling counters from cpu.stat.
    pub fn cpu_stats(&self) -> Result<CgroupCpuStats> {
        let content = read_control(&self.path, "cpu.stat")?;
        let mut stats = CgroupCpuStats::default();
        for line in content.lines() {
            let mut fields = line.split_whitespace();
            let key = fields.next().context("cpu.stat key is missing")?;
            let value: u64 = fields
                .next()
                .context("cpu.stat value is missing")?
                .parse()
                .with_context(|| format!("parsing cpu.stat {key}"))?;
            if fields.next().is_some() {
                bail!("unexpected fields in cpu.stat");
            }
            match key {
                "usage_usec" => stats.usage_usec = value,
                "user_usec" => stats.user_usec = value,
                "system_usec" => stats.system_usec = value,
                "nr_periods" => stats.nr_periods = value,
                "nr_throttled" => stats.nr_throttled = value,
                "throttled_usec" => stats.throttled_usec = value,
                _ => {}
            }
        }
        Ok(stats)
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
    fn opens_only_existing_real_instance_cgroup_directories() {
        let root = std::env::temp_dir().join(format!("vct-cgroup-test-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&root).unwrap();
        let id = uuid::Uuid::new_v4().to_string();
        let instance_path = root.join(&id);
        fs::create_dir(&instance_path).unwrap();

        let opened = InstanceCgroup::open_existing(&root, &id).unwrap();
        assert_eq!(opened.path(), instance_path.as_path());

        let link_id = uuid::Uuid::new_v4().to_string();
        std::os::unix::fs::symlink(&instance_path, root.join(&link_id)).unwrap();
        assert!(InstanceCgroup::open_existing(&root, &link_id).is_err());
        assert!(InstanceCgroup::open_existing(&root, &uuid::Uuid::new_v4().to_string()).is_err());

        fs::remove_file(root.join(link_id)).unwrap();
        fs::remove_dir(instance_path).unwrap();
        fs::remove_dir(root).unwrap();
    }

    #[test]
    fn reapplies_persisted_limits_to_an_existing_empty_instance_cgroup() {
        let root =
            std::env::temp_dir().join(format!("vct-cgroup-restore-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&root).unwrap();
        let id = uuid::Uuid::new_v4().to_string();
        let path = root.join(&id);
        fs::create_dir(&path).unwrap();
        fs::write(path.join("memory.max"), "max").unwrap();
        fs::write(path.join("cpu.max"), "max 100000").unwrap();
        fs::write(path.join("pids.max"), "max").unwrap();
        fs::write(path.join("cgroup.procs"), "").unwrap();

        let expected = CgroupLimits {
            memory_max_bytes: 3 * 1024 * 1024 * 1024,
            cpu_quota_micros: 200_000,
            cpu_period_micros: 100_000,
            pids_max: 4096,
        };
        let cgroup = InstanceCgroup::create(&root, &id, expected).unwrap();
        assert_eq!(cgroup.limits().unwrap(), expected);
        assert!(cgroup.is_empty().unwrap());

        for control in ["memory.max", "cpu.max", "pids.max", "cgroup.procs"] {
            fs::remove_file(path.join(control)).unwrap();
        }
        fs::remove_dir(path).unwrap();
        fs::remove_dir(root).unwrap();
    }

    #[test]
    fn reads_back_enforced_limits_and_reports_empty_groups() {
        let root =
            std::env::temp_dir().join(format!("vct-cgroup-controls-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&root).unwrap();
        let id = uuid::Uuid::new_v4().to_string();
        let path = root.join(&id);
        fs::create_dir(&path).unwrap();
        fs::write(path.join("memory.max"), "134217728\\n").unwrap();
        fs::write(path.join("cpu.max"), "200000 100000").unwrap();
        fs::write(path.join("pids.max"), "128\\n").unwrap();
        fs::write(path.join("cgroup.procs"), "").unwrap();
        let cgroup = InstanceCgroup { path: path.clone() };
        assert_eq!(
            cgroup.limits().unwrap(),
            CgroupLimits {
                memory_max_bytes: 134_217_728,
                cpu_quota_micros: 200_000,
                cpu_period_micros: 100_000,
                pids_max: 128,
            }
        );
        assert!(cgroup.is_empty().unwrap());
        for control in ["memory.max", "cpu.max", "pids.max", "cgroup.procs"] {
            fs::remove_file(path.join(control)).unwrap();
        }
        fs::remove_dir(path).unwrap();
        fs::remove_dir(root).unwrap();
    }

    #[test]
    fn reads_memory_events_and_cpu_throttling_counters() {
        let root =
            std::env::temp_dir().join(format!("vct-cgroup-metrics-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&root).unwrap();
        let id = uuid::Uuid::new_v4().to_string();
        let path = root.join(&id);
        fs::create_dir(&path).unwrap();
        fs::write(
            path.join("memory.events"),
            "low 1\nhigh 2\nmax 3\noom 4\noom_kill 5\noom_group_kill 6\n",
        )
        .unwrap();
        fs::write(path.join("cpu.stat"), "usage_usec 100\nuser_usec 60\nsystem_usec 40\nnr_periods 10\nnr_throttled 2\nthrottled_usec 25\n").unwrap();
        let cgroup = InstanceCgroup { path: path.clone() };
        assert_eq!(
            cgroup.memory_events().unwrap(),
            CgroupMemoryEvents {
                low: 1,
                high: 2,
                max: 3,
                oom: 4,
                oom_kill: 5,
                oom_group_kill: 6,
            }
        );
        assert_eq!(
            cgroup.cpu_stats().unwrap(),
            CgroupCpuStats {
                usage_usec: 100,
                user_usec: 60,
                system_usec: 40,
                nr_periods: 10,
                nr_throttled: 2,
                throttled_usec: 25,
            }
        );
        for control in ["memory.events", "cpu.stat"] {
            fs::remove_file(path.join(control)).unwrap();
        }
        fs::remove_dir(path).unwrap();
        fs::remove_dir(root).unwrap();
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
