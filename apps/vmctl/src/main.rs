use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use std::{env, fs, path::PathBuf, time::Duration};
use uuid::Uuid;
use vm_core::VmConfig;
use vm_runtime::Runtime;
use vm_state::{Registry, RegistryError, VmStatus};

#[derive(Parser)]
#[command(name = "vectolith-vm", version, about = "VECTOLITH VM management CLI")]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    Validate {
        config: PathBuf,
    },
    /// Create a new QCOW2 virtual disk (size in GiB).
    CreateDisk {
        path: PathBuf,
        size_gib: u64,
    },
    /// Inspect a QCOW2 virtual disk.
    InspectDisk {
        path: PathBuf,
    },
    /// Run a read-only QCOW2 consistency check.
    CheckDisk {
        path: PathBuf,
    },
    /// Create an internal QCOW2 snapshot (VM must be stopped).
    SnapshotCreate {
        path: PathBuf,
        name: String,
        #[arg(long)]
        registry: Option<PathBuf>,
    },
    /// List internal QCOW2 snapshots.
    SnapshotList {
        path: PathBuf,
    },
    /// Restore an internal QCOW2 snapshot (VM must be stopped).
    SnapshotRestore {
        path: PathBuf,
        name: String,
        #[arg(long)]
        registry: Option<PathBuf>,
    },
    /// Delete an internal QCOW2 snapshot (VM must be stopped).
    SnapshotDelete {
        path: PathBuf,
        name: String,
        #[arg(long)]
        registry: Option<PathBuf>,
    },
    Start {
        config: PathBuf,
        #[arg(long)]
        qmp_socket: PathBuf,
        #[arg(long)]
        pidfile: PathBuf,
        #[arg(long)]
        registry: Option<PathBuf>,
    },
    /// Hot-attach an additional QCOW2 disk to a running VM.
    AttachDisk {
        qmp_socket: PathBuf,
        path: PathBuf,
        device_id: String,
        #[arg(long)]
        registry: Option<PathBuf>,
    },
    /// Request hot-detach of a VirtIO disk from a running VM.
    DetachDisk {
        qmp_socket: PathBuf,
        device_id: String,
        #[arg(long, default_value_t = 30)]
        timeout_secs: u64,
        #[arg(long)]
        registry: Option<PathBuf>,
    },
    /// List disks recorded as attached to a VM.
    DiskList {
        qmp_socket: PathBuf,
        #[arg(long)]
        registry: Option<PathBuf>,
    },
    Status {
        qmp_socket: PathBuf,
    },
    Shutdown {
        qmp_socket: PathBuf,
        #[arg(long, default_value_t = 120)]
        timeout_secs: u64,
        #[arg(long)]
        registry: Option<PathBuf>,
    },
    ForceStop {
        qmp_socket: PathBuf,
        #[arg(long, default_value_t = 15)]
        timeout_secs: u64,
        #[arg(long)]
        registry: Option<PathBuf>,
    },
    Reconcile {
        #[arg(long)]
        registry: Option<PathBuf>,
    },
    List {
        #[arg(long)]
        registry: Option<PathBuf>,
    },
    Show {
        uuid: Uuid,
        #[arg(long)]
        registry: Option<PathBuf>,
    },
}

fn default_registry_path() -> Result<PathBuf> {
    if let Some(path) = env::var_os("XDG_STATE_HOME") {
        return Ok(PathBuf::from(path).join("vectolith-vm/registry.json"));
    }
    let home = env::var_os("HOME").context("HOME is not set; pass --registry explicitly")?;
    Ok(PathBuf::from(home).join(".local/state/vectolith-vm/registry.json"))
}

fn open_registry(path: Option<PathBuf>) -> Result<Registry> {
    Ok(Registry::open(path.unwrap_or(default_registry_path()?))?)
}

fn load_config(path: &PathBuf) -> Result<VmConfig> {
    let raw = fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    Ok(toml::from_str(&raw)?)
}

fn require_disk_stopped(registry: &Registry, disk: &std::path::Path) -> Result<()> {
    let disk = fs::canonicalize(disk)
        .with_context(|| format!("resolving disk path {}", disk.display()))?;
    let records = registry.list()?;
    let matches: Vec<_> = records
        .into_iter()
        .filter(|record| {
            fs::canonicalize(&record.config.storage.disk)
                .map(|registered| registered == disk)
                .unwrap_or(false)
        })
        .collect();

    if matches.is_empty() {
        bail!("disk is not registered to a VM; refusing snapshot mutation");
    }

    for record in matches {
        if matches!(
            record.status,
            VmStatus::Starting | VmStatus::Running | VmStatus::Stopping
        ) {
            bail!(
                "VM {} is {}: snapshot mutation requires a stopped VM",
                record.config.vm.name,
                record.status.as_str()
            );
        }
        if Runtime::is_running(&record.pidfile, &record.qmp_socket)? {
            bail!(
                "VM {} still has a matching live QEMU process; refusing snapshot mutation",
                record.config.vm.name
            );
        }
    }
    Ok(())
}

fn begin_start(registry: &Registry, vm: &VmConfig, qmp: PathBuf, pid: PathBuf) -> Result<()> {
    match registry.get(vm.vm.uuid) {
        Ok(record) => {
            if matches!(
                record.status,
                VmStatus::Running | VmStatus::Starting | VmStatus::Stopping
            ) {
                bail!(
                    "VM {} is already in state {}",
                    vm.vm.name,
                    record.status.as_str()
                );
            }
            registry.update_definition(vm.vm.uuid, vm.clone(), qmp, pid)?;
            registry.transition(vm.vm.uuid, VmStatus::Starting, None)?;
        }
        Err(RegistryError::NotFound(_)) => {
            registry.register(vm.clone(), qmp, pid)?;
            registry.transition(vm.vm.uuid, VmStatus::Starting, None)?;
        }
        Err(error) => return Err(error.into()),
    }
    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    let runtime = Runtime::default();

    match cli.command {
        Commands::CreateDisk { path, size_gib } => {
            let bytes = size_gib
                .checked_mul(1024_u64.pow(3))
                .context("disk size in GiB overflows the supported byte range")?;
            let info = vm_storage::create_qcow2(&path, bytes)?;
            println!(
                "Created {} ({} GiB virtual)",
                info.path.display(),
                info.virtual_size_bytes / 1024_u64.pow(3)
            );
        }
        Commands::InspectDisk { path } => {
            let info = vm_storage::inspect(&path)?;
            println!("Path: {}", info.path.display());
            println!("Format: {}", info.format);
            println!("Virtual size: {} bytes", info.virtual_size_bytes);
            if let Some(actual) = info.actual_size_bytes {
                println!("Actual size: {} bytes", actual);
            }
        }
        Commands::CheckDisk { path } => {
            vm_storage::check(&path)?;
            println!("QCOW2 consistency check passed: {}", path.display());
        }
        Commands::SnapshotCreate {
            path,
            name,
            registry: registry_path,
        } => {
            let registry = open_registry(registry_path)?;
            require_disk_stopped(&registry, &path)?;
            vm_storage::create_snapshot(&path, &name)?;
            println!("Snapshot created: {name}");
        }
        Commands::SnapshotList { path } => {
            for snapshot in vm_storage::list_snapshots(&path)? {
                println!(
                    "{}\t{}\t{}\t{}",
                    snapshot.id, snapshot.name, snapshot.date, snapshot.vm_clock
                );
            }
        }
        Commands::SnapshotRestore {
            path,
            name,
            registry: registry_path,
        } => {
            let registry = open_registry(registry_path)?;
            require_disk_stopped(&registry, &path)?;
            vm_storage::restore_snapshot(&path, &name)?;
            println!("Snapshot restored: {name}");
        }
        Commands::SnapshotDelete {
            path,
            name,
            registry: registry_path,
        } => {
            let registry = open_registry(registry_path)?;
            require_disk_stopped(&registry, &path)?;
            vm_storage::delete_snapshot(&path, &name)?;
            println!("Snapshot deleted: {name}");
        }
        Commands::Validate { config } => {
            let vm = load_config(&config)?;
            vm.validate_for_initial_backend()?;
            println!("Configuration valid: {}", vm.vm.name);
        }
        Commands::Start {
            config,
            qmp_socket,
            pidfile,
            registry: registry_path,
        } => {
            let vm = load_config(&config)?;
            vm.validate_for_initial_backend()?;
            let registry = open_registry(registry_path)?;
            begin_start(&registry, &vm, qmp_socket.clone(), pidfile.clone())?;

            if let Err(error) = runtime.start(&vm, &qmp_socket, &pidfile) {
                let _ = registry.transition(vm.vm.uuid, VmStatus::Failed, Some(error.to_string()));
                return Err(error);
            }
            if let Err(error) = Runtime::wait_for_socket(&qmp_socket, 50).await {
                let _ = registry.transition(vm.vm.uuid, VmStatus::Failed, Some(error.to_string()));
                return Err(error);
            }
            if !Runtime::is_running(&pidfile, &qmp_socket)? {
                let error = anyhow::anyhow!("QEMU process exited before startup completed");
                let _ = registry.transition(vm.vm.uuid, VmStatus::Failed, Some(error.to_string()));
                return Err(error);
            }

            // Re-apply registry-owned hot-plugged disks after every VM start.
            let saved = registry.get(vm.vm.uuid)?;
            for disk in saved.attached_disks.values() {
                if let Err(error) =
                    Runtime::attach_disk(&qmp_socket, &disk.path, &disk.device_id).await
                {
                    let message = format!(
                        "failed to restore attached disk {}: {error}",
                        disk.device_id
                    );
                    let _ =
                        Runtime::force_stop(&pidfile, &qmp_socket, Duration::from_secs(15)).await;
                    let _ =
                        registry.transition(vm.vm.uuid, VmStatus::Failed, Some(message.clone()));
                    bail!("{message}");
                }
            }
            registry.transition(vm.vm.uuid, VmStatus::Running, None)?;
            println!("VM launched: {} ({})", vm.vm.name, vm.vm.uuid);
        }
        Commands::AttachDisk {
            qmp_socket,
            path,
            device_id,
            registry: registry_path,
        } => {
            let registry = open_registry(registry_path)?;
            let record = registry
                .list()?
                .into_iter()
                .find(|item| item.qmp_socket == qmp_socket)
                .context("VM not found in registry for this QMP socket")?;
            if record.status != VmStatus::Running
                || !Runtime::is_running(&record.pidfile, &record.qmp_socket)?
            {
                bail!("disk hot-attach requires a running VM");
            }
            let disk = fs::canonicalize(&path)
                .with_context(|| format!("resolving disk path {}", path.display()))?;
            vm_storage::inspect(&disk)?;
            if record.attached_disks.contains_key(&device_id) {
                bail!("device ID {device_id} is already present in the VM registry");
            }
            if record
                .attached_disks
                .values()
                .any(|attached| attached.path == disk)
            {
                bail!("this disk is already recorded as attached to the VM");
            }
            Runtime::attach_disk(&qmp_socket, &disk, &device_id).await?;
            let node_name = format!("vectolith_{device_id}");
            if let Err(error) = registry.record_attached_disk(
                record.config.vm.uuid,
                device_id.clone(),
                disk.clone(),
                node_name,
            ) {
                bail!(
                    "QEMU attached the disk at {}, but registry persistence failed: {error}. Reconcile the runtime inventory before further changes",
                    disk.display()
                );
            }
            println!(
                "Disk attached to {} as {} ({})",
                record.config.vm.name,
                device_id,
                disk.display()
            );
        }
        Commands::DetachDisk {
            qmp_socket,
            device_id,
            timeout_secs,
            registry: registry_path,
        } => {
            let registry = open_registry(registry_path)?;
            let record = registry
                .list()?
                .into_iter()
                .find(|item| item.qmp_socket == qmp_socket)
                .context("VM not found in registry for this QMP socket")?;
            if record.status != VmStatus::Running
                || !Runtime::is_running(&record.pidfile, &record.qmp_socket)?
            {
                bail!("disk hot-detach requires a running VM");
            }
            if !record.attached_disks.contains_key(&device_id) {
                bail!("device {device_id} is not present in the VM registry");
            }
            Runtime::detach_disk(&qmp_socket, &device_id, Duration::from_secs(timeout_secs))
                .await?;
            registry.remove_attached_disk(record.config.vm.uuid, &device_id)?;
            println!(
                "Disk detached from {}: {}",
                record.config.vm.name, device_id
            );
        }
        Commands::DiskList {
            qmp_socket,
            registry: registry_path,
        } => {
            let registry = open_registry(registry_path)?;
            let record = registry
                .list()?
                .into_iter()
                .find(|item| item.qmp_socket == qmp_socket)
                .context("VM not found in registry for this QMP socket")?;
            println!("VM: {} ({})", record.config.vm.name, record.config.vm.uuid);
            if record.attached_disks.is_empty() {
                println!("No additional disks are recorded.");
            } else {
                for disk in record.attached_disks.values() {
                    println!(
                        "{}\t{}\t{}",
                        disk.device_id,
                        disk.path.display(),
                        disk.node_name
                    );
                }
            }
        }
        Commands::Status { qmp_socket } => {
            println!(
                "{}",
                Runtime::qmp_command(&qmp_socket, "query-status").await?
            );
        }
        Commands::Shutdown {
            qmp_socket,
            timeout_secs,
            registry: registry_path,
        } => {
            let registry = open_registry(registry_path)?;
            let record = registry
                .list()?
                .into_iter()
                .find(|item| item.qmp_socket == qmp_socket)
                .context("VM not found in registry for this QMP socket")?;

            if record.status == VmStatus::Running {
                registry.transition(record.config.vm.uuid, VmStatus::Stopping, None)?;
            } else if record.status != VmStatus::Stopping {
                bail!(
                    "cannot gracefully shut down VM in state {}",
                    record.status.as_str()
                );
            }

            Runtime::graceful_shutdown(
                &record.pidfile,
                &record.qmp_socket,
                Duration::from_secs(timeout_secs),
            )
            .await?;
            registry.transition(record.config.vm.uuid, VmStatus::Stopped, None)?;
            println!("VM stopped: {}", record.config.vm.name);
        }
        Commands::ForceStop {
            qmp_socket,
            timeout_secs,
            registry: registry_path,
        } => {
            let registry = open_registry(registry_path)?;
            let record = registry
                .list()?
                .into_iter()
                .find(|item| item.qmp_socket == qmp_socket)
                .context("VM not found in registry for this QMP socket")?;

            if record.status == VmStatus::Running {
                registry.transition(record.config.vm.uuid, VmStatus::Stopping, None)?;
            } else if record.status != VmStatus::Stopping {
                bail!("cannot force-stop VM in state {}", record.status.as_str());
            }

            Runtime::force_stop(
                &record.pidfile,
                &record.qmp_socket,
                Duration::from_secs(timeout_secs),
            )
            .await?;
            registry.transition(record.config.vm.uuid, VmStatus::Stopped, None)?;
            println!("VM forcibly powered off: {}", record.config.vm.name);
        }
        Commands::Reconcile {
            registry: registry_path,
        } => {
            let registry = open_registry(registry_path)?;
            // Reconciliation is deliberately observational: it never changes
            // registry state or takes corrective/destructive action.
            for record in registry.list()? {
                let live = match Runtime::is_running(&record.pidfile, &record.qmp_socket) {
                    Ok(value) => value,
                    Err(error) => {
                        println!(
                            "{} ({}): PROCESS_IDENTITY_UNVERIFIED: {error}",
                            record.config.vm.name,
                            record.status.as_str()
                        );
                        continue;
                    }
                };
                println!(
                    "{}: registry={} process={}",
                    record.config.vm.name,
                    record.status.as_str(),
                    if live { "live" } else { "absent" }
                );
                if !live {
                    if matches!(
                        record.status,
                        VmStatus::Running | VmStatus::Starting | VmStatus::Stopping
                    ) {
                        println!(
                            "  DRIFT: registry expects an active process, but no matching QEMU process was found"
                        );
                    }
                    continue;
                }
                match Runtime::qmp_command(&record.qmp_socket, "query-block").await {
                    Ok(response) => match vm_runtime::qmp_inventory::parse_query_block(&response) {
                        Err(error) => println!("  QMP_INVENTORY_INVALID: {error}"),
                        Ok(blocks) => {
                            let mut matched = std::collections::BTreeSet::new();
                            for expected in record.attached_disks.values() {
                                let actual = blocks.iter().find(|block| {
                                    block.qdev.as_deref() == Some(expected.device_id.as_str())
                                        || block.device.as_deref()
                                            == Some(expected.device_id.as_str())
                                });
                                match actual {
                                    None => println!(
                                        "  DISK_MISSING: {} (registry node {})",
                                        expected.device_id, expected.node_name
                                    ),
                                    Some(actual) => {
                                        matched.insert(expected.device_id.as_str());
                                        let node_match = actual
                                            .node_name
                                            .as_deref()
                                            .map(|node| node == expected.node_name);
                                        let expected_path = expected.path.to_string_lossy();
                                        let path_match = actual
                                            .file
                                            .as_deref()
                                            .map(|path| path == expected_path.as_ref());
                                        if node_match == Some(false) || path_match == Some(false) {
                                            println!(
                                                "  DISK_MISMATCH: {} node_match={:?} path_match={:?} actual_node={:?} actual_file={:?}",
                                                expected.device_id,
                                                node_match,
                                                path_match,
                                                actual.node_name,
                                                actual.file
                                            );
                                        } else if node_match.is_none() || path_match.is_none() {
                                            println!(
                                                "  DISK_UNVERIFIED: {} node_match={:?} path_match={:?}",
                                                expected.device_id, node_match, path_match
                                            );
                                        } else {
                                            println!("  DISK_MATCH: {}", expected.device_id);
                                        }
                                    }
                                }
                            }
                            for actual in &blocks {
                                let identifier =
                                    actual.qdev.as_deref().or(actual.device.as_deref());
                                if let Some(identifier) = identifier.filter(|id| {
                                    id.starts_with("vectolith_")
                                        && !record.attached_disks.contains_key(*id)
                                }) {
                                    println!("  DISK_UNEXPECTED: {identifier}");
                                }
                            }
                            println!("  QMP_BLOCK_DEVICE_COUNT: {}", blocks.len());
                        }
                    },
                    Err(error) => println!("  QMP_UNAVAILABLE: {error}"),
                }
            }
        }
        Commands::List {
            registry: registry_path,
        } => {
            let registry = open_registry(registry_path)?;
            for record in registry.list()? {
                println!(
                    "{}\t{}\t{}",
                    record.config.vm.uuid,
                    record.status.as_str(),
                    record.config.vm.name
                );
            }
        }
        Commands::Show {
            uuid,
            registry: registry_path,
        } => {
            let registry = open_registry(registry_path)?;
            println!("{}", serde_json::to_string_pretty(&registry.get(uuid)?)?);
        }
    }
    Ok(())
}
