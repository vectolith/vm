use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use std::{env, fs, path::PathBuf, time::Duration};

use uuid::Uuid;
use vm_core::{Application, ApplicationId, ManagedImage, Tenant, TenantId, VmConfig};
use vm_runtime::{
    Runtime,
    platform::{
        HostArch, kvm_gate, resolve_emulator_from_path, resolve_firmware_pair,
    },
};
use vm_state::{Registry, RegistryError, TenancyStore, VmStatus};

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
    /// Register a VM definition using an existing QCOW2 disk.
    Create {
        config: PathBuf,
        #[arg(long)]
        qmp_socket: PathBuf,
        #[arg(long)]
        pidfile: PathBuf,
        #[arg(long)]
        registry: Option<PathBuf>,
    },
    /// Create a writable QCOW2 overlay backed by a verified cloud image.
    CreateOverlay {
        backing_image: PathBuf,
        target: PathBuf,
        size_gib: u64,
    },
    /// Create a new empty QCOW2 virtual disk (size in GiB).
    #[command(name = "create-disk")]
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
        /// Print the assembled QEMU command without creating files or launching it.
        #[arg(long)]
        dry_run: bool,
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
        #[arg(long)]
        registry: Option<PathBuf>,
    },
    /// Print the serial and virtio-console log for a registered VM.
    Logs {
        qmp_socket: PathBuf,
        #[arg(long)]
        registry: Option<PathBuf>,
    },
    /// Open an SSH session to a registered VM's forwarded guest port.
    Ssh {
        qmp_socket: PathBuf,
        #[arg(long)]
        identity_file: Option<PathBuf>,
        #[arg(long)]
        registry: Option<PathBuf>,
    },
    /// Grow a stopped VM's QCOW2 disk (size in GiB).
    Resize {
        qmp_socket: PathBuf,
        size_gib: u64,
        #[arg(long)]
        registry: Option<PathBuf>,
    },
    #[command(name = "stop", alias = "shutdown")]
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
    /// Register an integrating application and print its id.
    RegisterApplication {
        #[arg(long)]
        name: String,
        #[arg(long)]
        external_key: String,
        #[arg(long)]
        data_dir: Option<PathBuf>,
    },
    /// Register a tenant account inside an application.
    RegisterTenant {
        #[arg(long)]
        application_id: Uuid,
        #[arg(long)]
        subject: String,
        #[arg(long)]
        data_dir: Option<PathBuf>,
    },
    /// Issue an API key for an application. The key is printed once.
    RegisterApiKey {
        #[arg(long)]
        application_id: Uuid,
        #[arg(long)]
        data_dir: Option<PathBuf>,
    },
    /// Register a managed QCOW2 boot image for tenant provisioning.
    RegisterImage {
        #[arg(long)]
        reference: String,
        #[arg(long)]
        guest_os: String,
        #[arg(long)]
        path: PathBuf,
        #[arg(long)]
        data_dir: Option<PathBuf>,
    },
    /// List managed images.
    ListImages {
        #[arg(long)]
        data_dir: Option<PathBuf>,
    },
    /// List instances recorded for a tenant subject.
    ListInstances {
        #[arg(long)]
        external_subject: String,
        #[arg(long)]
        data_dir: Option<PathBuf>,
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
        Commands::RegisterApplication {
            name,
            external_key,
            data_dir,
        } => {
            admin_register_application(&name, &external_key, data_dir)?;
        }
        Commands::RegisterTenant {
            application_id,
            subject,
            data_dir,
        } => {
            admin_register_tenant(application_id, &subject, data_dir)?;
        }
        Commands::RegisterApiKey {
            application_id,
            data_dir,
        } => {
            admin_register_api_key(application_id, data_dir)?;
        }
        Commands::RegisterImage {
            reference,
            guest_os,
            path,
            data_dir,
        } => {
            admin_register_image(&reference, &guest_os, &path, data_dir)?;
        }
        Commands::ListImages { data_dir } => {
            admin_list_images(data_dir)?;
        }
        Commands::ListInstances {
            external_subject,
            data_dir,
        } => {
            admin_list_instances(&external_subject, data_dir)?;
        }
        Commands::CreateOverlay {
            backing_image,
            target,
            size_gib,
        } => {
            let checksum_path = PathBuf::from(format!("{}.sha256", backing_image.display()));
            let expected = fs::read_to_string(&checksum_path).with_context(|| {
                format!(
                    "missing published SHA-256 sidecar {}; run the Ubuntu image helper first",
                    checksum_path.display()
                )
            })?;
            let expected = expected.trim();
            if expected.len() != 64 || !expected.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                bail!("invalid published SHA-256 sidecar: {}", checksum_path.display());
            }
            let backing_image = fs::canonicalize(&backing_image)
                .context("resolving verified cloud image path")?;
            let actual = vm_state::sha256_file(&backing_image)?;
            if !actual.eq_ignore_ascii_case(expected) {
                bail!(
                    "cloud image checksum mismatch for {}; refusing to create boot overlay",
                    backing_image.display()
                );
            }
            let integrity_path = target.with_extension("backing.sha256");
            if fs::symlink_metadata(&integrity_path).is_ok() {
                bail!(
                    "backing integrity metadata already exists at {}; refusing to overwrite",
                    integrity_path.display()
                );
            }
            let bytes = size_gib
                .checked_mul(1024_u64.pow(3))
                .context("overlay size in GiB overflows the supported byte range")?;
            let info = vm_storage::create_qcow2_overlay_with_capacity(
                &backing_image,
                &target,
                bytes,
            )?;
            let integrity = format!("{}\n{}\n", backing_image.display(), expected);
            if let Err(error) = fs::write(&integrity_path, integrity) {
                let _ = fs::remove_file(&target);
                return Err(error).with_context(|| {
                    format!(
                        "writing backing-image integrity metadata {}",
                        integrity_path.display()
                    )
                });
            }
            println!(
                "Created verified QCOW2 overlay {} backed by {} ({} GiB virtual)",
                info.path.display(),
                backing_image.display(),
                info.virtual_size_bytes / 1024_u64.pow(3)
            );
        }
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
        Commands::Create {
            config,
            qmp_socket,
            pidfile,
            registry: registry_path,
        } => {
            let vm = load_config(&config)?;
            vm.validate_for_initial_backend()?;
            if !vm.storage.disk.is_file() {
                bail!(
                    "VM disk does not exist at {}; create it first with vectolith-vm create-disk",
                    vm.storage.disk.display()
                );
            }
            let disk_info = vm_storage::inspect(&vm.storage.disk)?;
            if disk_info.format != "qcow2" {
                bail!("VM disk must be QCOW2, found {}", disk_info.format);
            }
            let registry = open_registry(registry_path)?;
            registry.register(vm.clone(), qmp_socket, pidfile)?;
            println!("VM definition created: {} ({})", vm.vm.name, vm.vm.uuid);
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
            dry_run,
        } => {
            let mut vm = load_config(&config)?;
            vm.validate_for_initial_backend()?;
            if dry_run {
                println!("{}", runtime.dry_run(&vm, &qmp_socket, &pidfile)?);
                return Ok(());
            }
            kvm_gate(std::path::Path::new("/dev/kvm")).map_err(anyhow::Error::new)?;
            let mut ssh_private_key: Option<PathBuf> = None;
            if vm.cloud_init.enabled
                && vm.cloud_init.user_data_file.is_none()
                && vm.cloud_init
                    .ssh_authorized_keys
                    .iter()
                    .all(|key| key.trim().is_empty())
            {
                if let Some(parent) = pidfile
                    .parent()
                    .filter(|path| !path.as_os_str().is_empty())
                {
                    fs::create_dir_all(parent).with_context(|| {
                        format!("creating VM runtime directory {}", parent.display())
                    })?;
                }
                let key_path = pidfile.with_extension("id_ed25519");
                if !key_path.exists() {
                    let status = std::process::Command::new("ssh-keygen")
                        .arg("-q")
                        .arg("-t")
                        .arg("ed25519")
                        .arg("-N")
                        .arg("")
                        .arg("-C")
                        .arg(format!("vectolith-vm@{}", vm.vm.name))
                        .arg("-f")
                        .arg(&key_path)
                        .status()
                        .context("failed to run ssh-keygen for cloud-init access; install openssh-client")?;
                    if !status.success() {
                        bail!("ssh-keygen failed to create {}", key_path.display());
                    }
                }
                let public_key = fs::read_to_string(format!("{}.pub", key_path.display()))
                    .context("reading the generated cloud-init public key")?;
                vm.cloud_init
                    .ssh_authorized_keys
                    .push(public_key.trim().to_string());
                ssh_private_key = Some(key_path);
            }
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
            if let (Some(key), Some(port)) = (&ssh_private_key, vm.network.ssh_host_port) {
                println!(
                    "SSH: ssh -i {} -p {} {}@127.0.0.1",
                    key.display(),
                    port,
                    vm.cloud_init.user_or_default()
                );
            }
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
        Commands::Status {
            qmp_socket,
            registry: registry_path,
        } => {
            let registry = open_registry(registry_path)?;
            let record = registry
                .list()?
                .into_iter()
                .find(|item| item.qmp_socket == qmp_socket)
                .context("VM not found in registry for this QMP socket")?;
            let arch = HostArch::detect();
            println!("Host architecture: {arch}");
            println!("Machine type: {}", arch.machine_type());
            match resolve_emulator_from_path(arch) {
                Ok(path) => println!("QEMU emulator: {}", path.display()),
                Err(error) => println!("QEMU emulator: unavailable ({error})"),
            }
            match resolve_firmware_pair(arch) {
                Ok((code, vars)) => {
                    println!("UEFI firmware code: {}", code.display());
                    println!("UEFI variable-store template: {}", vars.display());
                }
                Err(error) => println!("UEFI firmware pair: unavailable ({error})"),
            }
            println!(
                "Per-VM UEFI variable store: {}",
                record.pidfile.with_extension("vars.fd").display()
            );
            println!("Disk: {}", record.config.storage.disk.display());
            println!(
                "Configured accelerator: {}",
                record.config.hardware.acceleration
            );
            match kvm_gate(std::path::Path::new("/dev/kvm")) {
                Ok(()) => println!("KVM device access: available"),
                Err(error) => println!("KVM device access: unavailable ({error})"),
            }
            println!("Registry status: {}", record.status.as_str());
            let running = Runtime::is_running(&record.pidfile, &record.qmp_socket)?;
            println!(
                "KVM use: {}",
                if running && record.config.hardware.acceleration == "kvm" {
                    "active (QEMU launched with accel=kvm)"
                } else {
                    "not active"
                }
            );
            if running {
                println!(
                    "QMP status: {}",
                    Runtime::qmp_command(&qmp_socket, "query-status").await?
                );
            } else {
                println!("QMP status: not running");
            }
        }
        Commands::Logs {
            qmp_socket,
            registry: registry_path,
        } => {
            let registry = open_registry(registry_path)?;
            let record = registry
                .list()?
                .into_iter()
                .find(|item| item.qmp_socket == qmp_socket)
                .context("VM not found in registry for this QMP socket")?;
            let serial_path = Runtime::console_log_path(&record.pidfile);
            println!("Serial console log: {}", serial_path.display());
            let serial_logs = fs::read_to_string(&serial_path)
                .with_context(|| format!("reading VM serial log {}", serial_path.display()))?;
            print!("{serial_logs}");
            let virtio_path = Runtime::virtio_console_log_path(&record.pidfile);
            if let Ok(virtio_logs) = fs::read_to_string(&virtio_path) {
                println!("\nVirtIO console log: {}", virtio_path.display());
                print!("{virtio_logs}");
            }
        }
        Commands::Ssh {
            qmp_socket,
            identity_file,
            registry: registry_path,
        } => {
            let registry = open_registry(registry_path)?;
            let record = registry
                .list()?
                .into_iter()
                .find(|item| item.qmp_socket == qmp_socket)
                .context("VM not found in registry for this QMP socket")?;
            let port = record
                .config
                .network
                .ssh_host_port
                .context("VM has no SSH host port forwarding configured")?;
            let identity = identity_file.or_else(|| {
                let candidate = record.pidfile.with_extension("id_ed25519");
                candidate.is_file().then_some(candidate)
            });
            let mut command = std::process::Command::new("ssh");
            command.arg("-p").arg(port.to_string());
            if let Some(identity) = identity {
                command.arg("-i").arg(identity);
            }
            let destination = format!(
                "{}@127.0.0.1",
                record.config.cloud_init.user_or_default()
            );
            println!("Connecting to {destination} on forwarded port {port}");
            command.arg(destination);
            let status = command.status().context("failed to launch ssh; install openssh-client")?;
            if !status.success() {
                bail!("ssh exited with status {status}");
            }
        }
        Commands::Resize {
            qmp_socket,
            size_gib,
            registry: registry_path,
        } => {
            let registry = open_registry(registry_path)?;
            let record = registry
                .list()?
                .into_iter()
                .find(|item| item.qmp_socket == qmp_socket)
                .context("VM not found in registry for this QMP socket")?;
            if matches!(
                record.status,
                VmStatus::Starting | VmStatus::Running | VmStatus::Stopping
            ) || Runtime::is_running(&record.pidfile, &record.qmp_socket)?
            {
                bail!("VM disk resize requires the VM to be stopped");
            }
            let bytes = size_gib
                .checked_mul(1024_u64.pow(3))
                .context("disk size in GiB overflows the supported byte range")?;
            let info = vm_storage::resize_qcow2(&record.config.storage.disk, bytes)?;
            println!(
                "Resized {} to {} GiB virtual capacity",
                info.path.display(),
                info.virtual_size_bytes / 1024_u64.pow(3)
            );
            println!(
                "The guest filesystem may require an in-guest growpart/resize operation."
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

fn default_data_dir() -> PathBuf {
    env::var_os("VECTOLITH_VM_DATA_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/var/lib/vectolith-vm"))
}

fn open_tenancy(data_dir: Option<PathBuf>) -> Result<TenancyStore> {
    let dir = data_dir.unwrap_or_else(default_data_dir);
    fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    Ok(TenancyStore::open(dir.join("tenancy.sqlite3"))?)
}

fn admin_register_application(
    name: &str,
    external_key: &str,
    data_dir: Option<PathBuf>,
) -> Result<()> {
    let store = open_tenancy(data_dir)?;
    let application = Application {
        id: ApplicationId::new(),
        name: name.to_owned(),
        external_key: external_key.to_owned(),
        enabled: true,
    };
    let application = store.register_application(application)?;
    println!("application_id\t{}", application.id);
    println!("external_key\t{}", application.external_key);
    Ok(())
}

fn admin_register_tenant(
    application_id: Uuid,
    subject: &str,
    data_dir: Option<PathBuf>,
) -> Result<()> {
    let store = open_tenancy(data_dir)?;
    let tenant = store.register_tenant(Tenant {
        id: TenantId::new(),
        application_id: ApplicationId(application_id),
        external_subject: subject.to_owned(),
        enabled: true,
    })?;
    println!("tenant_id\t{}", tenant.id);
    println!("external_subject\t{}", tenant.external_subject);
    Ok(())
}

fn admin_register_api_key(application_id: Uuid, data_dir: Option<PathBuf>) -> Result<()> {
    let store = open_tenancy(data_dir)?;
    let api_key = format!("vct_{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
    store.register_api_key(ApplicationId(application_id), &api_key)?;
    println!("api_key\t{api_key}");
    println!();
    println!("Store this key now: only its digest is persisted.");
    Ok(())
}

fn admin_register_image(
    reference: &str,
    guest_os: &str,
    path: &std::path::Path,
    data_dir: Option<PathBuf>,
) -> Result<()> {
    let store = open_tenancy(data_dir)?;
    let info = vm_storage::inspect(path)?;
    if info.format != "qcow2" {
        bail!(
            "managed images must be qcow2; {} is {}",
            path.display(),
            info.format
        );
    }
    let backing_path = fs::canonicalize(path)
        .with_context(|| format!("resolving image path {}", path.display()))?;
    let sha256 = vm_state::sha256_file(&backing_path)?;
    let image = store.register_managed_image(ManagedImage {
        reference: reference.to_owned(),
        guest_os: guest_os.to_owned(),
        format: info.format,
        sha256,
        backing_path,
        virtual_size_bytes: info.virtual_size_bytes,
        enabled: true,
    })?;
    println!("image_reference\t{}", image.reference);
    println!("virtual_size_bytes\t{}", image.virtual_size_bytes);
    println!("sha256\t{}", image.sha256);
    Ok(())
}

fn admin_list_images(data_dir: Option<PathBuf>) -> Result<()> {
    let store = open_tenancy(data_dir)?;
    for image in store.list_managed_images()? {
        println!(
            "{}\t{}\t{}\t{}",
            image.reference, image.guest_os, image.virtual_size_bytes, image.enabled
        );
    }
    Ok(())
}

fn admin_list_instances(external_subject: &str, data_dir: Option<PathBuf>) -> Result<()> {
    let store = open_tenancy(data_dir)?;
    let tenant = store
        .get_tenant_by_external_subject_any(external_subject)
        .context("resolving tenant subject")?;
    for instance in store.list_instances(tenant.application_id, tenant.id)? {
        println!(
            "{}\t{:?}\t{}\t{}",
            instance.id, instance.state, instance.spec.profile, instance.spec.image_reference
        );
    }
    Ok(())
}
