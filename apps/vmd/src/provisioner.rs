use anyhow::Context;
use std::{
    ffi::CString, os::unix::ffi::OsStrExt, path::PathBuf, process::Command, sync::Arc,
    time::Duration,
};
use tokio::time::sleep;
use vm_core::{
    FirmwareConfig, GuestArchitecture, GuestOs, HardwareConfig, InstanceState, StorageConfig,
    VmConfig, VmIdentity,
};
use vm_runtime::{
    Runtime,
    cgroup::{CgroupLimits, InstanceCgroup, require_leaf_placement, validate_delegated_root},
    platform::{HostArch, kvm_gate, resolve_emulator_from_path, resolve_firmware_pair},
};
use vm_state::{
    DiskAllocation, DiskAllocationStatus, HostCapacityLimits, Registry, TenancyStore,
    TenancyStoreError, VmStatus,
};
use vm_storage::{
    ManagedDiskRoot, ManagedVolumeRoot, create_qcow2_overlay_with_capacity, verify_qcow2_overlay,
};

const LEASE_SECONDS: u64 = 90;
const WORKER_POLL: Duration = Duration::from_secs(2);

/// Host resources the daemon can allocate, plus the accelerator it will use.
pub struct HostProfile {
    pub capacity: HostCapacityLimits,
    pub acceleration: String,
}

/// Read a positive integer override from the environment.
fn capacity_override(variable: &str) -> anyhow::Result<Option<u64>> {
    let Some(raw) = std::env::var_os(variable) else {
        return Ok(None);
    };
    let raw = raw.to_string_lossy();
    let parsed: u64 = raw
        .trim()
        .parse()
        .map_err(|_| anyhow::anyhow!("{variable} must be a positive integer, got {raw}"))?;
    if parsed == 0 {
        anyhow::bail!("{variable} must be greater than zero");
    }
    Ok(Some(parsed))
}

/// Apply an operator override, never allowing it to exceed the real host size.
fn clamp_override<T>(variable: &str, detected: T, ceiling: T) -> anyhow::Result<T>
where
    T: Copy + Ord + TryFrom<u64>,
{
    let Some(requested) = capacity_override(variable)? else {
        return Ok(detected);
    };
    let requested = T::try_from(requested)
        .map_err(|_| anyhow::anyhow!("{variable} is outside the supported range"))?;
    Ok(requested.min(ceiling).max(detected))
}

/// Total physical memory in MiB, used as the ceiling for memory overrides.
fn total_memory_mib() -> u64 {
    std::fs::read_to_string("/proc/meminfo")
        .ok()
        .and_then(|contents| {
            contents
                .lines()
                .find(|line| line.starts_with("MemTotal:"))
                .and_then(|line| line.split_whitespace().nth(1).map(str::to_owned))
        })
        .and_then(|kib| kib.parse::<u64>().ok())
        .map(|kib| kib / 1024)
        .unwrap_or(0)
}

/// Select the architecture-matched QEMU and UEFI stack, then require KVM.
/// Missing or inaccessible KVM is fatal; there is no TCG fallback.
fn detect_acceleration() -> anyhow::Result<String> {
    let arch = HostArch::detect();
    kvm_gate(std::path::Path::new("/dev/kvm"))
        .map_err(anyhow::Error::new)
        .context("checking required KVM access")?;
    resolve_emulator_from_path(arch)
        .map_err(anyhow::Error::new)
        .context("resolving the host QEMU emulator")?;
    resolve_firmware_pair(arch)
        .map_err(anyhow::Error::new)
        .context("resolving matching host UEFI firmware and variable-store templates")?;
    Ok("kvm".into())
}

/// Verify host prerequisites and create private service directories before
/// the daemon advertises provisioning readiness.
pub fn preflight(data_dir: &std::path::Path) -> anyhow::Result<HostProfile> {
    let acceleration = detect_acceleration()?;
    let cgroup_root = std::env::var_os("VECTOLITH_VM_CGROUP_ROOT")
        .map(PathBuf::from)
        .ok_or_else(|| {
            anyhow::anyhow!("VECTOLITH_VM_CGROUP_ROOT must point to a delegated cgroup v2 subtree")
        })?;
    let cgroup_root = validate_delegated_root(&cgroup_root)
        .context("validating delegated cgroup v2 resource controllers")?;
    let daemon_cgroup = require_leaf_placement(&cgroup_root)
        .context("checking the daemon sits inside a leaf of the delegated cgroup v2 subtree")?;
    println!("VECTOLITH VM daemon cgroup: {}", daemon_cgroup.display());

    let arch = HostArch::detect();
    let emulator = resolve_emulator_from_path(arch).map_err(anyhow::Error::new)?;
    for (binary, package) in [
        (emulator.as_os_str(), arch.emulator_package()),
        (std::ffi::OsStr::new("qemu-img"), "qemu-utils"),
        (std::ffi::OsStr::new("genisoimage"), "genisoimage"),
    ] {
        let output = Command::new(binary)
            .arg("--version")
            .output()
            .map_err(|error| {
                anyhow::anyhow!(
                    "{} is unavailable: {error}; install the {package} package",
                    binary.to_string_lossy()
                )
            })?;
        if !output.status.success() {
            anyhow::bail!(
                "{} --version failed (package {package}): {}",
                binary.to_string_lossy(),
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
    }
    ManagedDiskRoot::open(data_dir.join("disks"))?;
    ManagedDiskRoot::open(data_dir.join("runtime"))?;

    let detected_vcpus = u32::try_from(std::thread::available_parallelism()?.get())
        .map_err(|_| anyhow::anyhow!("host CPU count exceeds supported range"))?;
    let vcpus = detected_vcpus.saturating_sub(1);
    let memory_line = std::fs::read_to_string("/proc/meminfo")?
        .lines()
        .find(|line| line.starts_with("MemAvailable:"))
        .ok_or_else(|| anyhow::anyhow!("MemAvailable is missing from /proc/meminfo"))?
        .to_owned();
    let memory_kib: u64 = memory_line
        .split_whitespace()
        .nth(1)
        .ok_or_else(|| anyhow::anyhow!("MemAvailable value is malformed"))?
        .parse()?;
    let memory_mib = (memory_kib / 1024).saturating_sub(1024);
    let c_path = CString::new(data_dir.as_os_str().as_bytes())?;
    let mut stats: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(c_path.as_ptr(), &mut stats) } != 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    let disk_bytes = stats
        .f_bavail
        .saturating_mul(stats.f_frsize)
        .saturating_sub(1024 * 1024 * 1024);
    if vcpus == 0 || memory_mib == 0 || disk_bytes == 0 {
        anyhow::bail!("host reports no allocatable CPU, memory, or disk capacity");
    }
    // Operators running the daemon on a host whose free space is volatile
    // (CI, shared build machines) can pin the advertised capacity instead of
    // letting a momentarily small /proc/meminfo or statvfs reading reject
    // every create. Overrides are clamped to real host sizes so they can
    // never invent capacity the machine does not have.
    let capacity = HostCapacityLimits {
        vcpus: clamp_override("VECTOLITH_VM_CAPACITY_VCPUS", vcpus, detected_vcpus.max(1))?,
        memory_mib: clamp_override(
            "VECTOLITH_VM_CAPACITY_MEMORY_MIB",
            memory_mib,
            total_memory_mib().max(1),
        )?,
        disk_bytes: clamp_override(
            "VECTOLITH_VM_CAPACITY_DISK_BYTES",
            disk_bytes,
            stats.f_blocks.saturating_mul(stats.f_frsize).max(1),
        )?,
    };
    println!(
        "VECTOLITH VM host capacity: vcpus={} memory_mib={} disk_bytes={} acceleration={acceleration}",
        capacity.vcpus, capacity.memory_mib, capacity.disk_bytes
    );
    Ok(HostProfile {
        capacity,
        acceleration,
    })
}

pub async fn run(
    tenancy: Arc<TenancyStore>,
    registry: Arc<Registry>,
    data_dir: PathBuf,
    profile: HostProfile,
) {
    let HostProfile {
        capacity,
        acceleration,
    } = profile;
    let worker_id = format!("vmd-{}", std::process::id());
    let disk_root_path = data_dir.join("disks");
    let runtime_root = data_dir.join("runtime");
    let runtime_root_guard = match ManagedDiskRoot::open(&runtime_root) {
        Ok(root) => root,
        Err(error) => {
            eprintln!("VECTOLITH VM provisioner rejected runtime directory: {error}");
            return;
        }
    };
    let _runtime_root_guard = runtime_root_guard;
    let disk_root = match ManagedDiskRoot::open(&disk_root_path) {
        Ok(root) => root,
        Err(error) => {
            eprintln!("VECTOLITH VM provisioner rejected disk root: {error}");
            return;
        }
    };
    let volume_root = match ManagedVolumeRoot::open(data_dir.join("volumes")) {
        Ok(root) => root,
        Err(error) => {
            eprintln!("VECTOLITH VM provisioner rejected volume root: {error}");
            return;
        }
    };

    loop {
        match tenancy.claim_next_operation(&worker_id, LEASE_SECONDS) {
            Ok(Some(claim)) => {
                let runtime_was_running = registry
                    .get(claim.operation.instance_id.0)
                    .is_ok_and(|record| record.status == VmStatus::Running);
                let lifecycle = claim.operation.kind != "provision_instance";
                let outcome = if lifecycle {
                    lifecycle_with_heartbeat(
                        &tenancy,
                        &registry,
                        &runtime_root,
                        &disk_root,
                        &volume_root,
                        &worker_id,
                        claim.operation.id,
                        claim.operation.application_id,
                        claim.operation.tenant_id,
                        claim.operation.instance_id,
                        capacity,
                        &acceleration,
                        claim.operation.kind.as_str(),
                    )
                    .await
                } else {
                    provision_with_heartbeat(
                        &tenancy,
                        &registry,
                        &disk_root,
                        &volume_root,
                        &runtime_root,
                        &worker_id,
                        claim.operation.id,
                        claim.operation.application_id,
                        claim.operation.tenant_id,
                        claim.operation.instance_id,
                        capacity,
                        &acceleration,
                    )
                    .await
                };
                if let Err(error) = outcome {
                    if lifecycle {
                        eprintln!(
                            "VECTOLITH VM lifecycle operation {} ({}) failed: {error:#}",
                            claim.operation.id, claim.operation.kind
                        );
                        handle_lifecycle_failure(
                            &tenancy,
                            &registry,
                            &runtime_root,
                            claim.operation.id,
                            &worker_id,
                            claim.operation.application_id,
                            claim.operation.tenant_id,
                            claim.operation.instance_id,
                            claim.operation.kind.as_str(),
                            &error,
                        );
                        continue;
                    }
                    eprintln!(
                        "VECTOLITH VM provisioning operation {} failed: {error:#}",
                        claim.operation.id
                    );
                    let qmp_socket =
                        runtime_root.join(format!("{}.qmp", claim.operation.instance_id));
                    let pidfile = runtime_root.join(format!("{}.pid", claim.operation.instance_id));
                    let runtime_record = registry.get(claim.operation.instance_id.0).ok();
                    let runtime_stopped = if runtime_was_running {
                        false
                    } else {
                        match (
                            runtime_record.as_ref(),
                            Runtime::is_running(&pidfile, &qmp_socket),
                        ) {
                            (None, Ok(false)) if !pidfile.exists() && !qmp_socket.exists() => true,
                            (None, Ok(false)) => false,
                            (Some(record), Ok(false))
                                if !matches!(
                                    record.status,
                                    VmStatus::Starting | VmStatus::Running | VmStatus::Stopping
                                ) =>
                            {
                                true
                            }
                            (Some(_), Ok(false)) | (_, Err(_)) => false,
                            (Some(_), Ok(true)) => {
                                Runtime::force_stop(&pidfile, &qmp_socket, Duration::from_secs(15))
                                    .await
                                    .is_ok()
                            }
                            (None, Ok(true)) => false,
                        }
                    };
                    let mut cgroup_cleanup_verified = false;
                    if runtime_stopped {
                        if let Err(release_error) = tenancy.release_compute_capacity_claim(
                            claim.operation.id,
                            &worker_id,
                            claim.operation.instance_id,
                        ) {
                            eprintln!(
                                "VECTOLITH VM could not release compute capacity for {}: {release_error}",
                                claim.operation.instance_id
                            );
                        }
                        let was_active = runtime_record.as_ref().is_some_and(|record| {
                            matches!(
                                record.status,
                                VmStatus::Starting | VmStatus::Running | VmStatus::Stopping
                            )
                        });
                        if was_active {
                            let _ = registry.transition(
                                claim.operation.instance_id.0,
                                VmStatus::Failed,
                                Some(error.to_string()),
                            );
                        }
                        if let Some(root) =
                            std::env::var_os("VECTOLITH_VM_CGROUP_ROOT").map(PathBuf::from)
                        {
                            match InstanceCgroup::open_existing(
                                &root,
                                &claim.operation.instance_id.to_string(),
                            ) {
                                Ok(cgroup) => match cgroup.remove() {
                                    Ok(()) => {
                                        match tenancy.remove_instance_cgroup_binding(
                                            claim.operation.id,
                                            &worker_id,
                                            claim.operation.instance_id,
                                        ) {
                                            Ok(_) => cgroup_cleanup_verified = true,
                                            Err(binding_error) => eprintln!(
                                                "VECTOLITH VM removed cgroup but could not clear its durable binding {}: {binding_error}",
                                                claim.operation.instance_id
                                            ),
                                        }
                                    }
                                    Err(cleanup_error) => eprintln!(
                                        "VECTOLITH VM could not remove empty instance cgroup {}: {cleanup_error:#}",
                                        claim.operation.instance_id
                                    ),
                                },
                                Err(error)
                                    if error.downcast_ref::<std::io::Error>().is_some_and(
                                        |io| io.kind() == std::io::ErrorKind::NotFound,
                                    ) =>
                                {
                                    match tenancy.remove_instance_cgroup_binding(
                                        claim.operation.id,
                                        &worker_id,
                                        claim.operation.instance_id,
                                    ) {
                                        Ok(_) => cgroup_cleanup_verified = true,
                                        Err(binding_error) => eprintln!(
                                            "VECTOLITH VM found no cgroup but could not clear its durable binding {}: {binding_error}",
                                            claim.operation.instance_id
                                        ),
                                    }
                                }
                                Err(error) => eprintln!(
                                    "VECTOLITH VM could not safely inspect instance cgroup {}: {error:#}",
                                    claim.operation.instance_id
                                ),
                            }
                        }
                    }
                    if runtime_stopped
                        && cgroup_cleanup_verified
                        && let Err(release_error) = tenancy.release_compute_capacity_claim(
                            claim.operation.id,
                            &worker_id,
                            claim.operation.instance_id,
                        )
                    {
                        eprintln!(
                            "VECTOLITH VM retained compute capacity for {} because lease-guarded release failed: {release_error}",
                            claim.operation.instance_id
                        );
                    }
                    let release_disk = match tenancy
                        .get_disk_allocation(claim.operation.instance_id)
                    {
                        Ok(allocation) => {
                            if matches!(
                                allocation.status,
                                DiskAllocationStatus::Reserved | DiskAllocationStatus::Creating
                            ) {
                                let _ = tenancy.transition_disk_allocation(
                                    claim.operation.id,
                                    &worker_id,
                                    claim.operation.instance_id,
                                    DiskAllocationStatus::Failed,
                                );
                            }
                            matches!(
                                std::fs::symlink_metadata(&allocation.overlay_path),
                                Err(ref fs_error) if fs_error.kind() == std::io::ErrorKind::NotFound
                            )
                        }
                        Err(TenancyStoreError::NotFound) => true,
                        Err(_) => false,
                    };
                    if runtime_stopped
                        && cgroup_cleanup_verified
                        && release_disk
                        && let Err(release_error) = tenancy.release_disk_capacity_claim(
                            claim.operation.id,
                            &worker_id,
                            claim.operation.instance_id,
                        )
                    {
                        eprintln!(
                            "VECTOLITH VM retained disk capacity for {} because lease-guarded release failed: {release_error}",
                            claim.operation.instance_id
                        );
                    }
                    let _ = tenancy.complete_operation_claim(
                        claim.operation.id,
                        &worker_id,
                        InstanceState::Failed,
                        Some(error.to_string()),
                    );
                }
            }
            Ok(None) => sleep(WORKER_POLL).await,
            Err(error) => {
                eprintln!("VECTOLITH VM provisioner claim failed: {error}");
                sleep(WORKER_POLL).await;
            }
        }
    }
}

// A provisioning attempt needs the full tenancy/registry/runtime/disk context.
#[allow(clippy::too_many_arguments)]
async fn provision_with_heartbeat(
    tenancy: &TenancyStore,
    registry: &Registry,
    disk_root: &ManagedDiskRoot,
    volume_root: &ManagedVolumeRoot,
    runtime_root: &std::path::Path,
    worker_id: &str,
    operation_id: vm_core::OperationId,
    application_id: vm_core::ApplicationId,
    tenant_id: vm_core::TenantId,
    instance_id: vm_core::InstanceId,
    capacity: HostCapacityLimits,
    acceleration: &str,
) -> anyhow::Result<()> {
    let work = provision_one(
        tenancy,
        registry,
        disk_root,
        volume_root,
        runtime_root,
        worker_id,
        operation_id,
        application_id,
        tenant_id,
        instance_id,
        capacity,
        acceleration,
    );
    tokio::pin!(work);
    loop {
        tokio::select! {
            result = &mut work => return result,
            _ = sleep(Duration::from_secs(20)) => {
                tenancy.renew_operation_claim(operation_id, worker_id, LEASE_SECONDS)
                    .map_err(|error| anyhow::anyhow!("provisioning lease renewal failed: {error}"))?;
            }
        }
    }
}

/// Resolve the guest root disk and the SSH host port that must front it.
///
/// Volume-backed instances boot the durable workspace volume instead of a
/// disposable overlay, so their data, machine identity and host keys survive a
/// guest replacement. The volume is attached to exactly one instance at a time
/// and its SSH port is reserved once, which keeps the reconnect address stable
/// across stop/start and re-provision.
#[allow(clippy::too_many_arguments)]
async fn resolve_root_disk(
    tenancy: &TenancyStore,
    disk_root: &ManagedDiskRoot,
    volume_root: &ManagedVolumeRoot,
    operation_id: vm_core::OperationId,
    worker_id: &str,
    instance: &vm_core::Instance,
    image: &vm_core::ManagedImage,
    instance_id: vm_core::InstanceId,
) -> anyhow::Result<(PathBuf, u16)> {
    let Some(volume_id) = instance.spec.volume_id else {
        let allocation = ensure_disk_allocation(
            tenancy,
            disk_root,
            operation_id,
            worker_id,
            instance_id,
            &image.backing_path,
            &image.reference,
            &image.sha256,
            instance.spec.resources.disk_capacity_bytes,
        )
        .await?;
        let port = tenancy.allocate_ssh_port(instance_id)?;
        return Ok((allocation.overlay_path, port));
    };
    let volume = tenancy.get_volume(volume_id)?;
    if volume.application_id != instance.ownership.application_id
        || volume.tenant_id != instance.ownership.tenant_id
    {
        anyhow::bail!("workspace volume belongs to a different tenant");
    }
    if volume.capacity_bytes != instance.spec.resources.disk_capacity_bytes {
        anyhow::bail!("instance disk capacity does not match its workspace volume");
    }
    if volume.image_reference != image.reference {
        anyhow::bail!("workspace volume was created from a different managed image");
    }
    volume_root.validate_disk_path(volume_id, &volume.disk_path)?;
    let disk = volume.disk_path.clone();
    let metadata = std::fs::symlink_metadata(&disk)
        .with_context(|| format!("workspace volume disk is missing at {}", disk.display()))?;
    if !metadata.file_type().is_file() {
        anyhow::bail!("workspace volume disk is not a regular file");
    }
    let backing = image.backing_path.clone();
    let capacity = volume.capacity_bytes;
    let verify_disk = disk.clone();
    tokio::task::spawn_blocking(move || verify_qcow2_overlay(&verify_disk, &backing, capacity))
        .await??;
    let integrity_backing = image.backing_path.canonicalize()?;
    ensure_backing_integrity_metadata(&disk, &integrity_backing, &image.sha256)?;
    let attached = tenancy.attach_volume(volume_id, instance_id)?;
    let port = tenancy.allocate_volume_ssh_port(volume_id)?;
    tenancy.bind_instance_ssh_port(instance_id, port)?;
    Ok((attached.disk_path, port))
}
#[allow(clippy::too_many_arguments)]
async fn ensure_disk_allocation(
    tenancy: &TenancyStore,
    disk_root: &ManagedDiskRoot,
    operation_id: vm_core::OperationId,
    worker_id: &str,
    instance_id: vm_core::InstanceId,
    backing_path: &std::path::Path,
    image_reference: &str,
    image_sha256: &str,
    capacity_bytes: u64,
) -> anyhow::Result<DiskAllocation> {
    let expected_overlay = disk_root.overlay_path(instance_id);
    let mut allocation = match tenancy.get_disk_allocation(instance_id) {
        Ok(existing) => existing,
        Err(TenancyStoreError::NotFound) => tenancy.reserve_disk_allocation(
            operation_id,
            worker_id,
            instance_id,
            image_reference,
            expected_overlay.clone(),
            capacity_bytes,
        )?,
        Err(error) => return Err(error.into()),
    };

    disk_root.validate_overlay_path(instance_id, &allocation.overlay_path)?;
    let expected_backing = backing_path.canonicalize()?;
    if allocation.backing_path.canonicalize()? != expected_backing
        || allocation.capacity_bytes != capacity_bytes
        || allocation.image_reference != image_reference
    {
        anyhow::bail!(
            "persisted disk allocation does not match the selected managed image and instance capacity"
        );
    }

    let target_metadata = std::fs::symlink_metadata(&allocation.overlay_path);
    let target_exists = match target_metadata {
        Ok(metadata) if metadata.file_type().is_file() => true,
        Ok(_) => anyhow::bail!("existing overlay target is not a regular file; refusing adoption"),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
        Err(error) => return Err(error.into()),
    };

    match allocation.status.clone() {
        DiskAllocationStatus::Failed => {
            anyhow::bail!("disk allocation is marked failed and requires operator review")
        }
        DiskAllocationStatus::Allocated => {
            if !target_exists {
                anyhow::bail!(
                    "allocated disk overlay is missing; refusing to recreate it automatically"
                );
            }
            let overlay = allocation.overlay_path.clone();
            let backing = expected_backing.clone();
            tokio::task::spawn_blocking(move || {
                verify_qcow2_overlay(&overlay, &backing, capacity_bytes)?;
                Ok::<(), anyhow::Error>(())
            })
            .await??;
        }
        DiskAllocationStatus::Reserved | DiskAllocationStatus::Creating => {
            if allocation.status == DiskAllocationStatus::Reserved {
                allocation = tenancy.transition_disk_allocation(
                    operation_id,
                    worker_id,
                    instance_id,
                    DiskAllocationStatus::Creating,
                )?;
            }
            let overlay = allocation.overlay_path.clone();
            let backing = expected_backing.clone();
            tokio::task::spawn_blocking(move || {
                if target_exists {
                    // Adopt only after exact backing-chain and virtual-capacity verification.
                    verify_qcow2_overlay(&overlay, &backing, capacity_bytes)?;
                } else {
                    create_qcow2_overlay_with_capacity(&backing, &overlay, capacity_bytes)?;
                    verify_qcow2_overlay(&overlay, &backing, capacity_bytes)?;
                }
                Ok::<(), anyhow::Error>(())
            })
            .await??;
            allocation = tenancy.transition_disk_allocation(
                operation_id,
                worker_id,
                instance_id,
                DiskAllocationStatus::Allocated,
            )?;
        }
    }
    ensure_backing_integrity_metadata(&allocation.overlay_path, &expected_backing, image_sha256)?;
    Ok(allocation)
}

fn ensure_backing_integrity_metadata(
    overlay: &std::path::Path,
    backing: &std::path::Path,
    expected_sha256: &str,
) -> anyhow::Result<()> {
    if expected_sha256.len() != 64 || !expected_sha256.bytes().all(|byte| byte.is_ascii_hexdigit())
    {
        anyhow::bail!("managed image has an invalid SHA-256 digest");
    }
    let metadata_path = overlay.with_extension("backing.sha256");
    let expected = format!("{}\n{}\n", backing.display(), expected_sha256);
    match std::fs::symlink_metadata(&metadata_path) {
        Ok(metadata) if metadata.file_type().is_file() => {
            let existing = std::fs::read_to_string(&metadata_path)?;
            if existing != expected {
                anyhow::bail!(
                    "overlay backing-image integrity metadata does not match the selected managed image: {}",
                    metadata_path.display()
                );
            }
        }
        Ok(_) => anyhow::bail!(
            "overlay backing-image integrity metadata is not a regular file: {}",
            metadata_path.display()
        ),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let temporary = metadata_path.with_extension("backing.sha256.tmp");
            std::fs::write(&temporary, expected)?;
            std::fs::rename(&temporary, &metadata_path)?;
        }
        Err(error) => return Err(error.into()),
    }
    Ok(())
}

/// QEMU itself consumes host memory in addition to guest RAM. Reserve
/// and enforce a fixed 256 MiB per-instance overhead so the cgroup ceiling
/// does not equal guest RAM and immediately OOM the emulator.
const QEMU_MEMORY_OVERHEAD_MIB: u64 = 256;

/// Host memory reserved for an instance: guest RAM plus the emulator overhead.
/// Provisioning and every later start must agree on this value because the
/// reservation is idempotent only for an identical request.
fn reserved_host_memory_mib(instance: &vm_core::Instance) -> anyhow::Result<u64> {
    instance
        .spec
        .resources
        .memory_mib
        .checked_add(QEMU_MEMORY_OVERHEAD_MIB)
        .ok_or_else(|| {
            anyhow::anyhow!("guest memory plus QEMU overhead overflows host reservation")
        })
}

/// Kernel-enforced cgroup limits for an instance, derived from its immutable
/// specification. Provisioning and every later start must compute the same
/// limits so a restarted guest never runs outside its resource boundary.
fn instance_cgroup_limits(instance: &vm_core::Instance) -> anyhow::Result<CgroupLimits> {
    let memory_max_bytes = reserved_host_memory_mib(instance)?
        .checked_mul(1024 * 1024)
        .ok_or_else(|| {
            anyhow::anyhow!("guest memory plus QEMU overhead overflows cgroup byte limit")
        })?;
    let cpu_quota_micros = u64::from(instance.spec.resources.vcpus)
        .checked_mul(100_000)
        .ok_or_else(|| anyhow::anyhow!("requested CPU quota overflows cgroup limit"))?;
    Ok(CgroupLimits {
        memory_max_bytes,
        cpu_quota_micros,
        cpu_period_micros: 100_000,
        pids_max: 4096,
    })
}

/// Prepare the persisted instance cgroup before a restart. The durable binding
/// must match the instance identity and resource specification, and the kernel
/// must report the same limits after the empty leaf is restored.
fn prepare_instance_cgroup_for_start(
    tenancy: &TenancyStore,
    instance: &vm_core::Instance,
) -> anyhow::Result<InstanceCgroup> {
    let binding = tenancy
        .get_instance_cgroup(instance.id)
        .map_err(|error| anyhow::anyhow!("durable cgroup binding is unavailable: {error}"))?;
    if binding.relative_path != instance.id.to_string() {
        anyhow::bail!("durable cgroup identity does not match the instance");
    }
    let expected = instance_cgroup_limits(instance)?;
    let stored = CgroupLimits {
        memory_max_bytes: binding.memory_max_bytes,
        cpu_quota_micros: binding.cpu_quota_micros,
        cpu_period_micros: binding.cpu_period_micros,
        pids_max: binding.pids_max,
    };
    if stored != expected {
        anyhow::bail!("durable cgroup limits do not match the instance resource specification");
    }
    let root = validate_delegated_root(&binding.root_path)
        .context("validating the delegated cgroup v2 root recorded for the instance")?;
    let cgroup = InstanceCgroup::create(&root, &binding.relative_path, expected)
        .context("preparing the instance cgroup for restart")?;
    let enforced = cgroup.limits()?;
    if enforced != expected {
        anyhow::bail!(
            "kernel cgroup limits differ from the durable binding after restart preparation"
        );
    }
    Ok(cgroup)
}

#[allow(clippy::too_many_arguments)]
async fn provision_one(
    tenancy: &TenancyStore,
    registry: &Registry,
    disk_root: &ManagedDiskRoot,
    volume_root: &ManagedVolumeRoot,
    runtime_root: &std::path::Path,
    worker_id: &str,
    operation_id: vm_core::OperationId,
    application_id: vm_core::ApplicationId,
    tenant_id: vm_core::TenantId,
    instance_id: vm_core::InstanceId,
    capacity: HostCapacityLimits,
    acceleration: &str,
) -> anyhow::Result<()> {
    tenancy.ensure_tenant_enabled(application_id, tenant_id)?;
    let instance = tenancy.get_instance(application_id, tenant_id, instance_id)?;
    let image = tenancy.resolve_image_for_instance(&instance.spec)?;
    let host_memory_reservation_mib = reserved_host_memory_mib(&instance)?;
    tenancy.reserve_instance_capacity(
        instance_id,
        instance.spec.resources.vcpus,
        host_memory_reservation_mib,
        instance.spec.resources.disk_capacity_bytes,
        capacity,
    )?;
    let (disk_path, ssh_host_port) = resolve_root_disk(
        tenancy,
        disk_root,
        volume_root,
        operation_id,
        worker_id,
        &instance,
        &image,
        instance_id,
    )
    .await?;
    if instance.state == InstanceState::Provisioning {
        tenancy.transition_instance_claim(operation_id, worker_id, InstanceState::Starting)?;
    } else if instance.state != InstanceState::Starting {
        anyhow::bail!(
            "instance state {:?} cannot enter provisioning recovery",
            instance.state
        );
    }

    let config = build_vm_config(&instance, acceleration, disk_path, Some(ssh_host_port))?;

    let qmp_socket = runtime_root.join(format!("{instance_id}.qmp"));
    let pidfile = runtime_root.join(format!("{instance_id}.pid"));
    match registry.get(instance_id.0) {
        Ok(record) if record.status == VmStatus::Running => {
            if !Runtime::is_running(&pidfile, &qmp_socket)? {
                anyhow::bail!(
                    "runtime registry says the instance is running but its QEMU process is absent"
                );
            }
            let status = Runtime::qmp_command(&qmp_socket, "query-status").await?;
            let guest_status = status
                .pointer("/return/status")
                .and_then(serde_json::Value::as_str);
            if !matches!(guest_status, Some("running" | "paused")) {
                anyhow::bail!("existing QEMU process is not in a verified running state: {status}");
            }
            tenancy.complete_provisioning_claim(
                operation_id,
                worker_id,
                &instance_id.to_string(),
            )?;
            return Ok(());
        }
        Ok(record)
            if matches!(
                record.status,
                VmStatus::Failed | VmStatus::Stopped | VmStatus::Defined
            ) =>
        {
            registry.update_definition(
                instance_id.0,
                config.clone(),
                qmp_socket.clone(),
                pidfile.clone(),
            )?;
        }
        Ok(record) => anyhow::bail!(
            "runtime record is in non-recoverable provisioning state: {}",
            record.status.as_str()
        ),
        Err(_) => {
            registry.register(config.clone(), qmp_socket.clone(), pidfile.clone())?;
        }
    }
    let cgroup_root = std::env::var_os("VECTOLITH_VM_CGROUP_ROOT")
        .map(PathBuf::from)
        .ok_or_else(|| anyhow::anyhow!("VECTOLITH_VM_CGROUP_ROOT is not configured"))?;
    let cgroup_root = validate_delegated_root(&cgroup_root)?;
    let memory_max_bytes = host_memory_reservation_mib
        .checked_mul(1024 * 1024)
        .ok_or_else(|| {
            anyhow::anyhow!("guest memory plus QEMU overhead overflows cgroup byte limit")
        })?;
    let cpu_quota_micros = u64::from(instance.spec.resources.vcpus)
        .checked_mul(100_000)
        .ok_or_else(|| anyhow::anyhow!("requested CPU quota overflows cgroup limit"))?;
    let cgroup_limits = CgroupLimits {
        memory_max_bytes,
        cpu_quota_micros,
        cpu_period_micros: 100_000,
        pids_max: 4096,
    };
    let instance_cgroup =
        InstanceCgroup::create(&cgroup_root, &instance_id.to_string(), cgroup_limits)?;
    tenancy.bind_instance_cgroup(
        operation_id,
        worker_id,
        instance_id,
        cgroup_root.clone(),
        cgroup_limits.memory_max_bytes,
        cgroup_limits.cpu_quota_micros,
        cgroup_limits.cpu_period_micros,
        cgroup_limits.pids_max,
    )?;

    tenancy.validate_operation_claim(operation_id, worker_id, instance_id)?;
    registry.transition(instance_id.0, VmStatus::Starting, None)?;

    let start_config = config.clone();
    let start_qmp = qmp_socket.clone();
    let start_pid = pidfile.clone();
    let start_cgroup = instance_cgroup.clone();
    tokio::task::spawn_blocking(move || {
        Runtime::default().start_with_cgroup(&start_config, &start_qmp, &start_pid, &start_cgroup)
    })
    .await??;
    Runtime::wait_for_socket(&qmp_socket, 100).await?;
    if !Runtime::is_running(&pidfile, &qmp_socket)? {
        anyhow::bail!("QEMU process identity could not be verified after startup");
    }
    let qemu_pid: u32 = std::fs::read_to_string(&pidfile)?
        .trim()
        .parse()
        .map_err(|_| anyhow::anyhow!("QEMU pidfile contains an invalid process ID"))?;
    if !instance_cgroup.contains_pid(qemu_pid)? {
        anyhow::bail!("QEMU process is not attached to its instance cgroup");
    }
    let status = Runtime::qmp_command(&qmp_socket, "query-status").await?;
    let guest_status = status
        .pointer("/return/status")
        .and_then(serde_json::Value::as_str);
    if !matches!(guest_status, Some("running" | "paused")) {
        anyhow::bail!("QEMU did not reach a running state: {status}");
    }

    registry.transition(instance_id.0, VmStatus::Running, None)?;
    if let Err(error) =
        tenancy.complete_provisioning_claim(operation_id, worker_id, &instance_id.to_string())
    {
        let _ = Runtime::force_stop(&pidfile, &qmp_socket, Duration::from_secs(15)).await;
        let _ = registry.transition(instance_id.0, VmStatus::Failed, Some(error.to_string()));
        return Err(error.into());
    }
    Ok(())
}

/// Build the QEMU description for a tenant instance. Guest OS support and
/// hardware limits are validated before the runtime ever sees the config.
fn build_vm_config(
    instance: &vm_core::Instance,
    acceleration: &str,
    disk: PathBuf,
    ssh_host_port: Option<u16>,
) -> anyhow::Result<VmConfig> {
    // A volume-backed guest keeps a stable cloud-init instance identity so a
    // replacement guest is treated as the same machine rather than a new
    // first boot that would re-run provisioning.
    let cloud_init_instance_id = instance.spec.volume_id.map(|id| id.to_string());
    let memory_mb = u32::try_from(instance.spec.resources.memory_mib)
        .map_err(|_| anyhow::anyhow!("requested memory exceeds backend limit"))?;
    let guest_os = match instance.spec.guest_os.to_ascii_lowercase().as_str() {
        "linux" => GuestOs::Linux,
        "windows" => anyhow::bail!("Windows guest provisioning is not enabled on this backend yet"),
        "macos" | "mac" => {
            anyhow::bail!("macOS guests are unavailable on the generic Linux backend")
        }
        other => anyhow::bail!("unsupported guest OS for the initial backend: {other}"),
    };
    let config = VmConfig {
        vm: VmIdentity {
            name: format!("vct-{}", instance.id),
            uuid: instance.id.0,
            architecture: match HostArch::detect() {
                HostArch::X86_64 => GuestArchitecture::X86_64,
                HostArch::Aarch64 => GuestArchitecture::Aarch64,
            },
            guest_os,
        },
        hardware: HardwareConfig {
            cpus: instance.spec.resources.vcpus,
            memory_mb,
            machine: HostArch::detect().machine_type().into(),
            acceleration: acceleration.to_owned(),
        },
        storage: StorageConfig {
            disk,
            format: "qcow2".into(),
        },
        firmware: FirmwareConfig {
            kind: "uefi".into(),
            secure_boot: false,
        },
        network: vm_core::NetworkConfig {
            mode: "user".into(),
            ssh_host_port,
            tap_interface: None,
        },
        cloud_init: vm_core::CloudInitConfig {
            enabled: true,
            hostname: Some(format!("vct-{}", instance.id)),
            user: Some("runner".into()),
            ssh_authorized_keys: instance.spec.ssh_authorized_keys.clone(),
            instance_id: cloud_init_instance_id,
            user_data_file: None,
        },
    };
    config.validate_for_initial_backend()?;
    Ok(config)
}

struct LifecycleContext<'a> {
    tenancy: &'a TenancyStore,
    registry: &'a Registry,
    runtime_root: &'a std::path::Path,
    disk_root: &'a ManagedDiskRoot,
    volume_root: &'a ManagedVolumeRoot,
    worker_id: &'a str,
    operation_id: vm_core::OperationId,
    application_id: vm_core::ApplicationId,
    tenant_id: vm_core::TenantId,
    instance_id: vm_core::InstanceId,
    capacity: HostCapacityLimits,
    acceleration: &'a str,
}

impl LifecycleContext<'_> {
    fn qmp_socket(&self) -> PathBuf {
        self.runtime_root.join(format!("{}.qmp", self.instance_id))
    }

    fn pidfile(&self) -> PathBuf {
        self.runtime_root.join(format!("{}.pid", self.instance_id))
    }
}

// A lifecycle attempt needs the same tenancy/runtime/disk context as provisioning.
#[allow(clippy::too_many_arguments)]
async fn lifecycle_with_heartbeat(
    tenancy: &TenancyStore,
    registry: &Registry,
    runtime_root: &std::path::Path,
    disk_root: &ManagedDiskRoot,
    volume_root: &ManagedVolumeRoot,
    worker_id: &str,
    operation_id: vm_core::OperationId,
    application_id: vm_core::ApplicationId,
    tenant_id: vm_core::TenantId,
    instance_id: vm_core::InstanceId,
    capacity: HostCapacityLimits,
    acceleration: &str,
    kind: &str,
) -> anyhow::Result<()> {
    let context = LifecycleContext {
        tenancy,
        registry,
        runtime_root,
        disk_root,
        volume_root,
        worker_id,
        operation_id,
        application_id,
        tenant_id,
        instance_id,
        capacity,
        acceleration,
    };
    let work = async {
        match kind {
            "start_instance" => start_one(&context).await,
            "stop_instance" => stop_one(&context).await,
            "delete_instance" => delete_one(&context).await,
            other => anyhow::bail!("unsupported operation kind: {other}"),
        }
    };
    tokio::pin!(work);
    loop {
        tokio::select! {
            result = &mut work => return result,
            _ = sleep(Duration::from_secs(20)) => {
                tenancy.renew_operation_claim(operation_id, worker_id, LEASE_SECONDS)
                    .map_err(|error| anyhow::anyhow!("operation lease renewal failed: {error}"))?;
            }
        }
    }
}

/// Record a failed lifecycle operation without leaving an instance in a state
/// that can neither be retried nor repaired. A failed start returns to Stopped
/// once its process and reservation are cleared; a failed stop records Failed
/// and, when QMP still verifies the guest as running, restores Ready.
#[allow(clippy::too_many_arguments)]
fn handle_lifecycle_failure(
    tenancy: &TenancyStore,
    registry: &Registry,
    runtime_root: &std::path::Path,
    operation_id: vm_core::OperationId,
    worker_id: &str,
    application_id: vm_core::ApplicationId,
    tenant_id: vm_core::TenantId,
    instance_id: vm_core::InstanceId,
    kind: &str,
    error: &anyhow::Error,
) {
    let message = format!("{error:#}");
    let qmp_socket = runtime_root.join(format!("{instance_id}.qmp"));
    let pidfile = runtime_root.join(format!("{instance_id}.pid"));
    let running = Runtime::is_running(&pidfile, &qmp_socket).unwrap_or(true);
    let current = tenancy
        .get_instance(application_id, tenant_id, instance_id)
        .ok();
    match kind {
        "start_instance" => {
            if running {
                // The guest process survived the failed start verification.
                // Record the operation failure, then restore the verified Ready
                // state so the control plane matches the running process.
                if tenancy
                    .complete_lifecycle_claim(
                        operation_id,
                        worker_id,
                        InstanceState::Failed,
                        Some(message),
                    )
                    .is_ok()
                {
                    let _ = tenancy.transition_instance(
                        application_id,
                        tenant_id,
                        instance_id,
                        InstanceState::Recovering,
                        Some("start verification failed; verifying running instance".into()),
                    );
                    let _ = tenancy.transition_instance(
                        application_id,
                        tenant_id,
                        instance_id,
                        InstanceState::Ready,
                        Some("start verification failed; VM verified running".into()),
                    );
                    let _ = registry.transition(instance_id.0, VmStatus::Running, None);
                }
                return;
            }
            if let Some(instance) = current
                && instance.state == InstanceState::Starting
            {
                let _ = tenancy.transition_instance(
                    application_id,
                    tenant_id,
                    instance_id,
                    InstanceState::Stopping,
                    Some(message.clone()),
                );
                let _ = tenancy.transition_instance(
                    application_id,
                    tenant_id,
                    instance_id,
                    InstanceState::Stopped,
                    Some(message.clone()),
                );
            }
            let _ = registry.transition(instance_id.0, VmStatus::Stopped, Some(message.clone()));
            let _ = tenancy.release_compute_capacity(instance_id);
            let _ = tenancy.complete_lifecycle_claim(
                operation_id,
                worker_id,
                InstanceState::Failed,
                Some(message),
            );
        }
        "stop_instance" if !running => {
            if let Some(instance) = current
                && instance.state == InstanceState::Stopping
            {
                let _ = tenancy.transition_instance(
                    application_id,
                    tenant_id,
                    instance_id,
                    InstanceState::Stopped,
                    Some(message.clone()),
                );
            }
            let _ = registry.transition(instance_id.0, VmStatus::Stopped, Some(message.clone()));
            let _ = tenancy.release_compute_capacity(instance_id);
            let _ = tenancy.complete_lifecycle_claim(
                operation_id,
                worker_id,
                InstanceState::Failed,
                Some(message),
            );
        }
        "stop_instance" => {
            // QMP still verifies the guest is running. Mark the operation failed
            // and restore the observable running state so stop can be retried.
            if tenancy
                .complete_lifecycle_claim(
                    operation_id,
                    worker_id,
                    InstanceState::Failed,
                    Some(message),
                )
                .is_ok()
            {
                let _ = tenancy.transition_instance(
                    application_id,
                    tenant_id,
                    instance_id,
                    InstanceState::Recovering,
                    Some("stop failed; verifying running instance".into()),
                );
                let _ = tenancy.transition_instance(
                    application_id,
                    tenant_id,
                    instance_id,
                    InstanceState::Ready,
                    Some("stop failed; VM remains verified running".into()),
                );
                let _ = registry.transition(instance_id.0, VmStatus::Running, None);
            }
        }
        _ => {
            let _ = tenancy.complete_lifecycle_claim(
                operation_id,
                worker_id,
                InstanceState::Failed,
                Some(message),
            );
        }
    }
}

/// Boot a stopped instance from its verified overlay. The instance only becomes
/// Ready after QMP confirms the guest is running.
async fn start_one(context: &LifecycleContext<'_>) -> anyhow::Result<()> {
    let LifecycleContext {
        tenancy,
        registry,
        worker_id,
        operation_id,
        application_id,
        tenant_id,
        instance_id,
        capacity,
        acceleration,
        disk_root,
        volume_root,
        ..
    } = context;
    tenancy.ensure_tenant_enabled(*application_id, *tenant_id)?;
    let instance = tenancy.get_instance(*application_id, *tenant_id, *instance_id)?;
    if instance.state != InstanceState::Stopped {
        anyhow::bail!("instance state {:?} cannot be started", instance.state);
    }
    let image = tenancy.resolve_image_for_instance(&instance.spec)?;
    let (disk_path, ssh_host_port) = resolve_root_disk(
        tenancy,
        disk_root,
        volume_root,
        *operation_id,
        worker_id,
        &instance,
        &image,
        *instance_id,
    )
    .await?;
    let config = build_vm_config(&instance, acceleration, disk_path, Some(ssh_host_port))?;
    let qmp_socket = context.qmp_socket();
    let pidfile = context.pidfile();
    if Runtime::is_running(&pidfile, &qmp_socket)? {
        anyhow::bail!("a QEMU process for this instance is already running");
    }
    let instance_cgroup = prepare_instance_cgroup_for_start(tenancy, &instance)?;
    tenancy.reserve_instance_capacity(
        *instance_id,
        instance.spec.resources.vcpus,
        reserved_host_memory_mib(&instance)?,
        instance.spec.resources.disk_capacity_bytes,
        *capacity,
    )?;
    tenancy.transition_lifecycle_claim(*operation_id, worker_id, InstanceState::Starting)?;
    match registry.get(instance_id.0) {
        Ok(_) => {
            registry.update_definition(
                instance_id.0,
                config.clone(),
                qmp_socket.clone(),
                pidfile.clone(),
            )?;
        }
        Err(_) => {
            registry.register(config.clone(), qmp_socket.clone(), pidfile.clone())?;
        }
    }
    registry.transition(instance_id.0, VmStatus::Starting, None)?;
    let start_config = config.clone();
    let start_qmp = qmp_socket.clone();
    let start_pid = pidfile.clone();
    let start_cgroup = instance_cgroup.clone();
    let started = async {
        tokio::task::spawn_blocking(move || {
            Runtime::default().start_with_cgroup(
                &start_config,
                &start_qmp,
                &start_pid,
                &start_cgroup,
            )
        })
        .await??;
        Runtime::wait_for_socket(&qmp_socket, 100).await?;
        if !Runtime::is_running(&pidfile, &qmp_socket)? {
            anyhow::bail!("QEMU process identity could not be verified after startup");
        }
        let qemu_pid: u32 = std::fs::read_to_string(&pidfile)?
            .trim()
            .parse()
            .map_err(|_| anyhow::anyhow!("QEMU pidfile contains an invalid process ID"))?;
        if !instance_cgroup.contains_pid(qemu_pid)? {
            anyhow::bail!("QEMU process is not attached to its instance cgroup");
        }
        let status = Runtime::qmp_command(&qmp_socket, "query-status").await?;
        let guest_status = status
            .pointer("/return/status")
            .and_then(serde_json::Value::as_str);
        if !matches!(guest_status, Some("running" | "paused")) {
            anyhow::bail!("QEMU did not reach a running state: {status}");
        }
        Ok::<(), anyhow::Error>(())
    }
    .await;
    if let Err(error) = started {
        let _ = Runtime::force_stop(&pidfile, &qmp_socket, Duration::from_secs(15)).await;
        if !Runtime::is_running(&pidfile, &qmp_socket).unwrap_or(true) {
            let _ = tenancy.release_compute_capacity(*instance_id);
            let _ = registry.transition(instance_id.0, VmStatus::Stopped, Some(error.to_string()));
        }
        return Err(error);
    }
    let _ = registry.transition(instance_id.0, VmStatus::Running, None);
    if let Err(error) =
        tenancy.complete_lifecycle_claim(*operation_id, worker_id, InstanceState::Ready, None)
    {
        let _ = Runtime::force_stop(&pidfile, &qmp_socket, Duration::from_secs(15)).await;
        let _ = tenancy.release_compute_capacity(*instance_id);
        let _ = registry.transition(instance_id.0, VmStatus::Failed, Some(error.to_string()));
        return Err(error.into());
    }
    Ok(())
}

/// Gracefully stop a running instance and release its compute reservation.
async fn stop_one(context: &LifecycleContext<'_>) -> anyhow::Result<()> {
    let LifecycleContext {
        tenancy,
        registry,
        worker_id,
        operation_id,
        application_id,
        tenant_id,
        instance_id,
        ..
    } = context;
    let instance = tenancy.get_instance(*application_id, *tenant_id, *instance_id)?;
    if !matches!(instance.state, InstanceState::Ready | InstanceState::Busy) {
        anyhow::bail!("instance state {:?} cannot be stopped", instance.state);
    }
    let qmp_socket = context.qmp_socket();
    let pidfile = context.pidfile();
    tenancy.transition_lifecycle_claim(*operation_id, worker_id, InstanceState::Stopping)?;
    let _ = registry.transition(instance_id.0, VmStatus::Stopping, None);
    Runtime::graceful_shutdown(&pidfile, &qmp_socket, Duration::from_secs(60)).await?;
    if Runtime::is_running(&pidfile, &qmp_socket)? {
        anyhow::bail!("QEMU process is still running after graceful shutdown");
    }
    let _ = registry.transition(instance_id.0, VmStatus::Stopped, None);
    tenancy.release_compute_capacity(*instance_id)?;
    tenancy.complete_lifecycle_claim(*operation_id, worker_id, InstanceState::Stopped, None)?;
    Ok(())
}

/// Destroy an instance: stop QEMU if present, remove the overlay and runtime
/// files, then retire its capacity reservation and runtime binding.
async fn delete_one(context: &LifecycleContext<'_>) -> anyhow::Result<()> {
    let LifecycleContext {
        tenancy,
        registry,
        worker_id,
        operation_id,
        application_id,
        tenant_id,
        instance_id,
        disk_root,
        ..
    } = context;
    let instance = tenancy.get_instance(*application_id, *tenant_id, *instance_id)?;
    if instance.state == InstanceState::Deleted {
        tenancy.complete_lifecycle_claim(*operation_id, worker_id, InstanceState::Deleted, None)?;
        return Ok(());
    }
    let qmp_socket = context.qmp_socket();
    let pidfile = context.pidfile();
    tenancy.transition_lifecycle_claim(*operation_id, worker_id, InstanceState::Deleting)?;
    if Runtime::is_running(&pidfile, &qmp_socket)? {
        Runtime::force_stop(&pidfile, &qmp_socket, Duration::from_secs(30)).await?;
    }
    if Runtime::is_running(&pidfile, &qmp_socket)? {
        anyhow::bail!("QEMU process is still running after forced termination");
    }
    // Remove the kernel-enforced cgroup leaf and its durable binding now that
    // no process can be running under it. A missing cgroup is already clean.
    match tenancy.get_instance_cgroup(*instance_id) {
        Ok(binding) => {
            match InstanceCgroup::open_existing(&binding.root_path, &binding.relative_path) {
                Ok(cgroup) => {
                    cgroup
                        .remove()
                        .context("removing the instance cgroup during delete")?;
                }
                Err(error)
                    if error
                        .downcast_ref::<std::io::Error>()
                        .is_some_and(|io| io.kind() == std::io::ErrorKind::NotFound) => {}
                Err(error) => {
                    return Err(error.context("inspecting the instance cgroup during delete"));
                }
            }
            let _ = tenancy.remove_instance_cgroup_binding(
                *operation_id,
                worker_id,
                *instance_id,
            );
        }
        Err(TenancyStoreError::NotFound) => {}
        Err(error) => return Err(error.into()),
    }
    let _ = std::fs::remove_file(Runtime::console_log_path(&pidfile));
    let _ = std::fs::remove_file(Runtime::virtio_console_log_path(&pidfile));
    let _ = std::fs::remove_file(pidfile.with_extension("vars.fd"));
    let _ = std::fs::remove_file(pidfile.with_extension("seed.iso"));
    let _ = std::fs::remove_dir_all(pidfile.with_extension("seed.d"));
    let _ = std::fs::remove_file(&pidfile);
    let _ = std::fs::remove_file(&qmp_socket);
    // A workspace volume is durable: deleting the instance releases the disk
    // but keeps it so a replacement guest re-attaches the same data.
    if let Some(volume_id) = instance.spec.volume_id {
        match tenancy.detach_volume(volume_id, *instance_id) {
            Ok(_) => {}
            Err(TenancyStoreError::VolumeInUse) => {
                anyhow::bail!("workspace volume is held by another instance")
            }
            Err(error) => return Err(error.into()),
        }
    } else if let Ok(allocation) = tenancy.get_disk_allocation(*instance_id) {
        disk_root.validate_overlay_path(*instance_id, &allocation.overlay_path)?;
        match std::fs::remove_file(&allocation.overlay_path) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        tenancy.release_disk_capacity(*instance_id)?;
    }
    let _ = tenancy.release_compute_capacity(*instance_id);
    let _ = registry.remove(instance_id.0);
    tenancy.complete_lifecycle_claim(*operation_id, worker_id, InstanceState::Deleted, None)?;
    Ok(())
}
