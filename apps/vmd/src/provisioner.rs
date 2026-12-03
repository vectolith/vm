use std::{path::PathBuf, sync::Arc, time::Duration};
use tokio::time::sleep;
use vm_core::{
    FirmwareConfig, GuestArchitecture, GuestOs, HardwareConfig, InstanceState,
    StorageConfig, VmConfig, VmIdentity,
};
use vm_runtime::Runtime;
use vm_state::{
    DiskAllocationStatus, Registry, TenancyStore, VmStatus,
};
use vm_storage::{create_qcow2_overlay_with_capacity, verify_qcow2_overlay, ManagedDiskRoot};

const LEASE_SECONDS: u64 = 90;
const WORKER_POLL: Duration = Duration::from_secs(2);

pub async fn run(
    tenancy: Arc<TenancyStore>,
    registry: Arc<Registry>,
    data_dir: PathBuf,
) {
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

    loop {
        match tenancy.claim_next_operation(&worker_id, LEASE_SECONDS) {
            Ok(Some(claim)) => {
                if let Err(error) = provision_with_heartbeat(
                    &tenancy, &registry, &disk_root, &runtime_root,
                    &worker_id, claim.operation.id, claim.operation.application_id,
                    claim.operation.tenant_id, claim.operation.instance_id,
                ).await {
                    eprintln!("VECTOLITH VM provisioning operation {} failed: {error:#}", claim.operation.id);
                    if let Ok(allocation) = tenancy.get_disk_allocation(claim.operation.instance_id) {
                        if matches!(allocation.status, DiskAllocationStatus::Reserved | DiskAllocationStatus::Creating) {
                            let _ = tenancy.transition_disk_allocation(
                                claim.operation.id, &worker_id, claim.operation.instance_id,
                                DiskAllocationStatus::Failed,
                            );
                        }
                    }
                    let _ = tenancy.complete_operation_claim(
                        claim.operation.id, &worker_id, InstanceState::Failed,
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

async fn provision_with_heartbeat(
    tenancy: &TenancyStore,
    registry: &Registry,
    disk_root: &ManagedDiskRoot,
    runtime_root: &std::path::Path,
    worker_id: &str,
    operation_id: vm_core::OperationId,
    application_id: vm_core::ApplicationId,
    tenant_id: vm_core::TenantId,
    instance_id: vm_core::InstanceId,
) -> anyhow::Result<()> {
    let work = provision_one(
        tenancy, registry, disk_root, runtime_root, worker_id,
        operation_id, application_id, tenant_id, instance_id,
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

async fn provision_one(
    tenancy: &TenancyStore,
    registry: &Registry,
    disk_root: &ManagedDiskRoot,
    runtime_root: &std::path::Path,
    worker_id: &str,
    operation_id: vm_core::OperationId,
    application_id: vm_core::ApplicationId,
    tenant_id: vm_core::TenantId,
    instance_id: vm_core::InstanceId,
) -> anyhow::Result<()> {
    let instance = tenancy.get_instance(application_id, tenant_id, instance_id)?;
    let image = tenancy.resolve_image_for_instance(&instance.spec)?;
    let overlay = disk_root.overlay_path(instance_id);
    let allocation = tenancy.reserve_disk_allocation(
        operation_id, worker_id, instance_id, &image.reference,
        overlay.clone(), instance.spec.resources.disk_capacity_bytes,
    )?;
    tenancy.transition_disk_allocation(
        operation_id, worker_id, instance_id, DiskAllocationStatus::Creating,
    )?;
    tenancy.transition_instance(
        application_id, tenant_id, instance_id, InstanceState::Starting, None,
    )?;

    create_qcow2_overlay_with_capacity(
        &allocation.backing_path, &allocation.overlay_path, allocation.capacity_bytes,
    )?;
    verify_qcow2_overlay(
        &allocation.overlay_path, &allocation.backing_path, allocation.capacity_bytes,
    )?;
    tenancy.transition_disk_allocation(
        operation_id, worker_id, instance_id, DiskAllocationStatus::Allocated,
    )?;

    let memory_mb = u32::try_from(instance.spec.resources.memory_mib)
        .map_err(|_| anyhow::anyhow!("requested memory exceeds backend limit"))?;
    let guest_os = match instance.spec.guest_os.to_ascii_lowercase().as_str() {
        "linux" => GuestOs::Linux,
        "windows" => GuestOs::Windows,
        "macos" | "mac" => anyhow::bail!("macOS guests are unavailable on the generic Linux backend"),
        _ => GuestOs::Other,
    };
    let config = VmConfig {
        vm: VmIdentity {
            name: format!("vct-{}", instance_id),
            uuid: instance_id.0,
            architecture: GuestArchitecture::X86_64,
            guest_os,
        },
        hardware: HardwareConfig {
            cpus: instance.spec.resources.vcpus,
            memory_mb,
            machine: "q35".into(),
            acceleration: "kvm".into(),
        },
        storage: StorageConfig { disk: overlay, format: "qcow2".into() },
        firmware: FirmwareConfig { kind: "bios".into(), secure_boot: false },
    };
    config.validate_for_initial_backend()?;

    let qmp_socket = runtime_root.join(format!("{instance_id}.qmp"));
    let pidfile = runtime_root.join(format!("{instance_id}.pid"));
    registry.register(config.clone(), qmp_socket.clone(), pidfile.clone())?;
    registry.transition(instance_id.0, VmStatus::Starting, None)?;

    Runtime::default().start(&config, &qmp_socket, &pidfile)?;
    Runtime::wait_for_socket(&qmp_socket, 100).await?;
    let status = Runtime::qmp_command(&qmp_socket, "query-status").await?;
    let guest_status = status.pointer("/return/status").and_then(serde_json::Value::as_str);
    if !matches!(guest_status, Some("running" | "paused")) {
        anyhow::bail!("QEMU did not reach a running state: {status}");
    }

    registry.transition(instance_id.0, VmStatus::Running, None)?;
    if let Err(error) = tenancy.bind_runtime(application_id, tenant_id, instance_id, &instance_id.to_string()) {
        let _ = Runtime::force_stop(&pidfile, &qmp_socket, Duration::from_secs(15)).await;
        let _ = registry.transition(instance_id.0, VmStatus::Failed, Some(error.to_string()));
        return Err(error.into());
    }
    if let Err(error) = tenancy.complete_operation_claim(operation_id, worker_id, InstanceState::Ready, None) {
        let _ = Runtime::force_stop(&pidfile, &qmp_socket, Duration::from_secs(15)).await;
        let _ = registry.transition(instance_id.0, VmStatus::Failed, Some(error.to_string()));
        return Err(error.into());
    }
    Ok(())
}
