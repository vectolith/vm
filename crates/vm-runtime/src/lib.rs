pub mod cgroup;
pub mod platform;
pub mod qmp_inventory;
pub mod recovery;
pub mod startup;

use anyhow::{Context, Result, bail};
use std::{
    fs,
    os::unix::process::CommandExt,
    path::{Path, PathBuf},
    process::Command,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::UnixStream,
    time::{Duration, Instant, sleep},
};
use crate::platform::{
    HostArch, format_argv, kvm_gate, resolve_emulator_from_path, resolve_firmware,
    resolve_firmware_vars,
};
use vm_core::{GuestArchitecture, VmConfig};

#[derive(Debug, Clone)]
pub struct Runtime {
    arch: HostArch,
}

impl Default for Runtime {
    fn default() -> Self {
        Self {
            arch: HostArch::detect(),
        }
    }
}

impl Runtime {
    /// Assemble the same architecture-specific QEMU command used by startup,
    /// without probing KVM, creating files, or launching a process.
    pub fn dry_run(
        &self,
        config: &VmConfig,
        qmp_socket: &Path,
        pidfile: &Path,
    ) -> Result<String> {
        config.validate_for_initial_backend()?;
        let guest_arch = match config.vm.architecture {
            GuestArchitecture::X86_64 => HostArch::X86_64,
            GuestArchitecture::Aarch64 => HostArch::Aarch64,
        };
        if guest_arch != self.arch {
            bail!(
                "guest architecture {} does not match host architecture {}",
                guest_arch,
                self.arch
            );
        }

        let emulator =
            resolve_emulator_from_path(self.arch).map_err(anyhow::Error::new)?;
        let firmware = resolve_firmware(self.arch).map_err(anyhow::Error::new)?;
        let _firmware_vars_template =
            resolve_firmware_vars(self.arch).map_err(anyhow::Error::new)?;
        let firmware_vars = pidfile.with_extension("vars.fd");
        let console_log = Self::console_log_path(pidfile);
        let virtio_console_log = Self::virtio_console_log_path(pidfile);

        let mut args = vec![
            emulator.display().to_string(),
            "-no-user-config".into(),
            "-name".into(),
            config.vm.name.clone(),
            "-machine".into(),
            format!("{},accel=kvm", self.arch.machine_type()),
            "-drive".into(),
            format!(
                "if=pflash,format=raw,readonly=on,file={}",
                firmware.display()
            ),
            "-drive".into(),
            format!(
                "if=pflash,format=raw,readonly=off,file={}",
                firmware_vars.display()
            ),
            "-display".into(),
            "none".into(),
            "-cpu".into(),
            "host".into(),
            "-smp".into(),
            config.hardware.cpus.to_string(),
            "-m".into(),
            config.hardware.memory_mb.to_string(),
            "-drive".into(),
            format!(
                "file={},format=qcow2,if=virtio",
                config.storage.disk.display()
            ),
        ];

        match config.network.mode.as_str() {
            "none" => args.extend(["-nic".into(), "none".into()]),
            "tap" => {
                let interface = config
                    .network
                    .tap_interface
                    .as_deref()
                    .context("tap network mode requires a TAP interface")?;
                args.extend([
                    "-nic".into(),
                    format!(
                        "tap,ifname={interface},script=no,downscript=no,model=virtio-net-pci"
                    ),
                ]);
            }
            _ => {
                let nic = match config.network.ssh_host_port {
                    Some(port) => format!(
                        "user,model=virtio-net-pci,hostfwd=tcp:127.0.0.1:{port}-:22"
                    ),
                    None => "user,model=virtio-net-pci".into(),
                };
                args.extend(["-nic".into(), nic]);
            }
        }

        args.extend([
            "-device".into(),
            "virtio-rng-pci".into(),
            "-device".into(),
            "virtio-serial-pci".into(),
            "-chardev".into(),
            format!(
                "file,id=vectolith-console,path={},append=on",
                virtio_console_log.display()
            ),
            "-device".into(),
            "virtconsole,chardev=vectolith-console".into(),
            "-serial".into(),
            format!("file:{}", console_log.display()),
            "-monitor".into(),
            "none".into(),
            "-boot".into(),
            "order=c".into(),
            "-rtc".into(),
            "base=utc".into(),
        ]);

        if config.cloud_init.enabled || config.cloud_init.user_data_file.is_some() {
            args.extend([
                "-drive".into(),
                format!(
                    "file={},format=raw,if=virtio,readonly=on",
                    pidfile.with_extension("seed.iso").display()
                ),
            ]);
        }
        args.extend([
            "-qmp".into(),
            format!("unix:{},server=on,wait=off", qmp_socket.display()),
            "-daemonize".into(),
            "-pidfile".into(),
            pidfile.display().to_string(),
        ]);
        Ok(format_argv(&args))
    }

    pub fn start(&self, config: &VmConfig, qmp_socket: &Path, pidfile: &Path) -> Result<()> {
        self.start_inner(config, qmp_socket, pidfile, None)
    }

    /// Start QEMU with cgroup membership established in the child before exec.
    /// The QEMU daemonized child inherits this membership across fork.
    pub fn start_with_cgroup(
        &self,
        config: &VmConfig,
        qmp_socket: &Path,
        pidfile: &Path,
        cgroup: &crate::cgroup::InstanceCgroup,
    ) -> Result<()> {
        self.start_inner(config, qmp_socket, pidfile, Some(cgroup))
    }

    fn start_inner(
        &self,
        config: &VmConfig,
        qmp_socket: &Path,
        pidfile: &Path,
        cgroup: Option<&crate::cgroup::InstanceCgroup>,
    ) -> Result<()> {
        config.validate_for_initial_backend()?;
        let guest_arch = match config.vm.architecture {
            GuestArchitecture::X86_64 => HostArch::X86_64,
            GuestArchitecture::Aarch64 => HostArch::Aarch64,
        };
        if guest_arch != self.arch {
            bail!(
                "guest architecture {} does not match host architecture {}; cross-architecture emulation is not supported",
                guest_arch,
                self.arch
            );
        }
        if config.hardware.acceleration != "kvm" {
            bail!("KVM is required; TCG software emulation is disabled");
        }
        kvm_gate(Path::new("/dev/kvm")).map_err(anyhow::Error::new)?;
        let emulator = resolve_emulator_from_path(self.arch).map_err(anyhow::Error::new)?;
        let firmware = resolve_firmware(self.arch).map_err(anyhow::Error::new)?;
        let firmware_vars_template = resolve_firmware_vars(self.arch).map_err(anyhow::Error::new)?;
        if !config.storage.disk.is_file() {
            bail!(
                "virtual disk does not exist: {}",
                config.storage.disk.display()
            );
        }
        if pidfile.exists() {
            if Self::is_running(pidfile, qmp_socket)? {
                bail!("a matching QEMU process is already running");
            }
            fs::remove_file(pidfile).context("removing stale QEMU pidfile")?;
            if qmp_socket.exists() {
                fs::remove_file(qmp_socket).context("removing stale QMP socket")?;
            }
        } else if qmp_socket.exists() {
            bail!("QMP socket exists without a pidfile; refusing to remove an unverified socket");
        }

        if let Some(parent) = qmp_socket
            .parent()
            .filter(|path| !path.as_os_str().is_empty())
        {
            fs::create_dir_all(parent)?;
        }
        if let Some(parent) = pidfile.parent().filter(|path| !path.as_os_str().is_empty()) {
            fs::create_dir_all(parent)?;
        }

        let firmware_vars_path = pidfile.with_extension("vars.fd");
        match fs::symlink_metadata(&firmware_vars_path) {
            Ok(metadata) if metadata.file_type().is_file() && metadata.len() > 0 => {}
            Ok(_) => bail!(
                "UEFI variable store is not a non-empty regular file: {}",
                firmware_vars_path.display()
            ),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                fs::copy(&firmware_vars_template, &firmware_vars_path)
                    .with_context(|| {
                        format!(
                            "creating per-VM UEFI variable store at {}",
                            firmware_vars_path.display()
                        )
                    })?;
            }
            Err(error) => return Err(error).context("inspecting per-VM UEFI variable store"),
        }
        let drive = format!(
            "file={},format=qcow2,if=virtio",
            config.storage.disk.display()
        );
        let qmp = format!("unix:{},server=on,wait=off", qmp_socket.display());
        let console_log = Self::console_log_path(pidfile);
        let virtio_console_log = Self::virtio_console_log_path(pidfile);
        if let Some(parent) = console_log.parent().filter(|p| !p.as_os_str().is_empty()) {
            fs::create_dir_all(parent)?;
        }
        let nic = match config.network.mode.as_str() {
            "none" => "none".to_string(),
            "tap" => {
                let interface = config
                    .network
                    .tap_interface
                    .as_deref()
                    .context("tap network mode requires a TAP interface")?;
                format!(
                    "tap,ifname={interface},script=no,downscript=no,model=virtio-net-pci"
                )
            }
            _ => match config.network.ssh_host_port {
                Some(port) => format!(
                    "user,model=virtio-net-pci,hostfwd=tcp:127.0.0.1:{port}-:22"
                ),
                None => "user,model=virtio-net-pci".to_string(),
            },
        };
        let mut command = Command::new(&emulator);
        command
            .arg("-no-user-config")
            .arg("-name")
            .arg(&config.vm.name)
            .arg("-machine")
            .arg(format!("{},accel=kvm", self.arch.machine_type()))
            .arg("-drive")
            .arg(format!(
                "if=pflash,format=raw,readonly=on,file={}",
                firmware.display()
            ))
            .arg("-drive")
            .arg(format!(
                "if=pflash,format=raw,readonly=off,file={}",
                firmware_vars_path.display()
            ))
            .arg("-display")
            .arg("none")
            .arg("-cpu")
            .arg("host")
            .arg("-smp")
            .arg(config.hardware.cpus.to_string())
            .arg("-m")
            .arg(config.hardware.memory_mb.to_string())
            .arg("-drive")
            .arg(drive)
            .arg("-nic")
            .arg(&nic)
            .arg("-device")
            .arg("virtio-rng-pci")
            .arg("-device")
            .arg("virtio-serial-pci")
            .arg("-chardev")
            .arg(format!(
                "file,id=vectolith-console,path={},append=on",
                virtio_console_log.display()
            ))
            .arg("-device")
            .arg("virtconsole,chardev=vectolith-console")
            .arg("-serial")
            .arg(format!("file:{}", console_log.display()))
            .arg("-monitor")
            .arg("none")
            .arg("-boot")
            .arg("order=c")
            .arg("-rtc")
            .arg("base=utc");
        if config.cloud_init.enabled || config.cloud_init.user_data_file.is_some() {
            let seed = Self::write_cloud_init_seed(config, pidfile)?;
            command.arg("-drive").arg(format!(
                "file={},format=raw,if=virtio,readonly=on",
                seed.display()
            ));
        }
        command
            .arg("-qmp")
            .arg(&qmp)
            .arg("-daemonize")
            .arg("-pidfile")
            .arg(pidfile);
        // The child records which errno stopped the cgroup migration so the
        // failure is reported as what it is instead of a bare exec error.
        let mut cgroup_errno = None;
        if let Some(cgroup) = cgroup {
            let control_path = std::ffi::CString::new(
                cgroup
                    .path()
                    .join("cgroup.procs")
                    .as_os_str()
                    .as_encoded_bytes(),
            )?;
            let cgroup_path = cgroup.path().to_path_buf();
            let errno_slot = std::sync::Arc::new(std::sync::atomic::AtomicI32::new(0));
            let child_errno = std::sync::Arc::clone(&errno_slot);
            unsafe {
                command.pre_exec(move || {
                    let record = |error: &std::io::Error| {
                        child_errno.store(
                            error.raw_os_error().unwrap_or(0),
                            std::sync::atomic::Ordering::SeqCst,
                        );
                    };
                    let fd = libc::open(control_path.as_ptr(), libc::O_WRONLY | libc::O_CLOEXEC);
                    if fd < 0 {
                        let error = std::io::Error::last_os_error();
                        record(&error);
                        return Err(error);
                    }
                    let pid = libc::getpid().to_string();
                    let written = libc::write(fd, pid.as_ptr().cast(), pid.len());
                    let write_error = if written == pid.len() as isize {
                        None
                    } else {
                        Some(std::io::Error::last_os_error())
                    };
                    libc::close(fd);
                    if let Some(error) = write_error {
                        record(&error);
                        return Err(error);
                    }
                    Ok(())
                });
            }
            cgroup_errno = Some((errno_slot, cgroup_path));
        }
        let status = command.status().map_err(|error| match &cgroup_errno {
            Some((errno_slot, cgroup_path))
                if errno_slot.load(std::sync::atomic::Ordering::SeqCst) != 0 =>
            {
                let errno = errno_slot.load(std::sync::atomic::Ordering::SeqCst);
                anyhow::anyhow!(
                    "failed to move QEMU into the instance cgroup {}: {}; cgroup v2 needs write access to the delegated subtree and the daemon itself must run inside that subtree",
                    cgroup_path.display(),
                    std::io::Error::from_raw_os_error(errno)
                )
            }
            _ => {
                let errno = error.raw_os_error().unwrap_or(0);
                anyhow::Error::new(error).context(format!(
                    "failed to execute QEMU binary {:?} (spawn errno {errno})",
                    emulator.display()
                ))
            }
        })?;

        if !status.success() {
            bail!("QEMU exited unsuccessfully");
        }
        Ok(())
    }

    /// Returns true only when the PID file points to a live process whose
    /// command line contains this VM's exact QMP socket argument.
    pub fn is_running(pidfile: &Path, qmp_socket: &Path) -> Result<bool> {
        let pid_text = match fs::read_to_string(pidfile) {
            Ok(value) => value,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(error).context("reading QEMU pidfile"),
        };
        let pid: u32 = pid_text
            .trim()
            .parse()
            .context("invalid PID in QEMU pidfile")?;
        let process_root = format!("/proc/{pid}");
        let executable = match fs::read_link(format!("{process_root}/exe")) {
            Ok(value) => value,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(error).context("reading QEMU executable identity"),
        };
        let executable_name = executable
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("");
        if !executable_name.starts_with("qemu-system-") || executable_name.ends_with(" (deleted)") {
            bail!("PID file executable is not a QEMU system emulator");
        }
        let process_status = fs::read_to_string(format!("{process_root}/status"))
            .context("reading QEMU process credentials")?;
        let real_uid = process_status
            .lines()
            .find_map(|line| line.strip_prefix("Uid:"))
            .and_then(|line| line.split_whitespace().next())
            .and_then(|value| value.parse::<u32>().ok())
            .context("QEMU process UID is unavailable")?;
        if real_uid != unsafe { libc::geteuid() } {
            bail!("QEMU process is not owned by the daemon effective user");
        }
        let cmdline_path = format!("{process_root}/cmdline");
        let cmdline = match fs::read(&cmdline_path) {
            Ok(value) => value,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(error).context("reading QEMU process command line"),
        };
        let expected_qmp = format!("unix:{},server=on,wait=off", qmp_socket.display());
        let args: Vec<&[u8]> = cmdline.split(|byte| *byte == 0).collect();
        let is_qemu = args.iter().any(|arg| {
            arg.starts_with(b"qemu-system-")
                || arg
                    .windows(b"qemu-system-".len())
                    .any(|window| window == b"qemu-system-")
        });
        let has_socket = args.contains(&expected_qmp.as_bytes());
        if !is_qemu || !has_socket {
            bail!(
                "PID file does not identify the expected QEMU process for {}",
                qmp_socket.display()
            );
        }
        Ok(true)
    }

    /// Render a NoCloud seed ISO next to the instance pidfile so first boot
    /// creates the configured account with the given SSH keys.
    fn write_cloud_init_seed(config: &VmConfig, pidfile: &Path) -> Result<PathBuf> {
        let seed_dir = pidfile.with_extension("seed.d");
        let seed_iso = pidfile.with_extension("seed.iso");
        fs::create_dir_all(&seed_dir)?;
        let hostname = config
            .cloud_init
            .hostname
            .clone()
            .filter(|name| !name.trim().is_empty())
            .unwrap_or_else(|| config.vm.name.clone());
        let user = config.cloud_init.user_or_default();
        let keys = config
            .cloud_init
            .ssh_authorized_keys
            .iter()
            .map(|key| key.trim())
            .filter(|key| !key.is_empty())
            .map(|key| format!("      - {key}\n"))
            .collect::<String>();
        let instance_id = config
            .cloud_init
            .instance_id
            .clone()
            .filter(|value| !value.trim().is_empty())
            .unwrap_or_else(|| config.vm.uuid.to_string());
        let meta_data = format!("instance-id: {instance_id}\nlocal-hostname: {hostname}\n");
        let user_data = if let Some(path) = &config.cloud_init.user_data_file {
            if !path.is_absolute() {
                bail!("cloud-init override path must be absolute: {}", path.display());
            }
            let metadata = fs::symlink_metadata(path)
                .with_context(|| format!("inspecting cloud-init override {}", path.display()))?;
            if !metadata.file_type().is_file() {
                bail!("cloud-init override must be a regular file: {}", path.display());
            }
            let contents = fs::read_to_string(path)
                .with_context(|| format!("reading cloud-init override {}", path.display()))?;
            if !contents.trim_start().starts_with("#cloud-config") {
                bail!("cloud-init override must begin with #cloud-config");
            }
            contents
        } else {
            format!(
                "#cloud-config\nhostname: {hostname}\nmanage_etc_hosts: true\nssh_pwauth: false\ngrowpart:\n  mode: auto\n  devices: ['/']\n  ignore_growroot_disabled: false\nresize_rootfs: true\nusers:\n  - name: {user}\n    shell: /bin/bash\n    sudo: ALL=(ALL) NOPASSWD:ALL\n    lock_passwd: true\n    ssh_authorized_keys:\n{keys}runcmd:\n  - [ systemctl, enable, --now, ssh ]\n"
            )
        };
        fs::write(seed_dir.join("meta-data"), meta_data)?;
        fs::write(seed_dir.join("user-data"), user_data)?;
        let _ = fs::remove_file(&seed_iso);
        let status = Command::new("genisoimage")
            .arg("-quiet")
            .arg("-output")
            .arg(&seed_iso)
            .arg("-volid")
            .arg("cidata")
            .arg("-joliet")
            .arg("-rock")
            .arg(seed_dir.join("user-data"))
            .arg(seed_dir.join("meta-data"))
            .status()
            .context("failed to run genisoimage for the cloud-init seed; install the genisoimage package")?;
        if !status.success() {
            bail!("genisoimage failed to build the cloud-init seed ISO");
        }
        Ok(seed_iso)
    }

    /// Serial console capture for an instance, kept next to its pidfile.
    pub fn console_log_path(pidfile: &Path) -> PathBuf {
        pidfile.with_extension("console.log")
    }

    /// Separate VirtIO console capture, alongside the serial UART log.
    pub fn virtio_console_log_path(pidfile: &Path) -> PathBuf {
        pidfile.with_extension("virtio-console.log")
    }

    pub async fn wait_for_socket(socket: &Path, attempts: usize) -> Result<()> {
        for _ in 0..attempts {
            if socket.exists() {
                return Ok(());
            }
            sleep(Duration::from_millis(100)).await;
        }
        bail!("QMP socket did not become available")
    }

    pub async fn wait_for_exit(pidfile: &Path, qmp_socket: &Path, timeout: Duration) -> Result<()> {
        let deadline = Instant::now() + timeout;
        loop {
            if !Self::is_running(pidfile, qmp_socket)? {
                let _ = fs::remove_file(pidfile);
                let _ = fs::remove_file(qmp_socket);
                return Ok(());
            }
            if Instant::now() >= deadline {
                bail!("QEMU is still running after {} seconds", timeout.as_secs());
            }
            sleep(Duration::from_millis(250)).await;
        }
    }

    async fn qmp_request(socket: &Path, request: serde_json::Value) -> Result<serde_json::Value> {
        let stream = UnixStream::connect(socket)
            .await
            .context("cannot connect to QMP socket")?;
        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        reader
            .read_line(&mut line)
            .await
            .context("reading QMP greeting")?;
        let greeting: serde_json::Value = serde_json::from_str(&line)?;
        if greeting.get("QMP").is_none() {
            bail!("invalid QMP greeting");
        }

        reader
            .get_mut()
            .write_all(b"{\"execute\":\"qmp_capabilities\",\"id\":\"vectolith-capabilities\"}\n")
            .await?;
        loop {
            line.clear();
            if reader.read_line(&mut line).await? == 0 {
                bail!("QMP closed during capability negotiation");
            }
            let value: serde_json::Value = serde_json::from_str(&line)?;
            if value.get("id").and_then(|v| v.as_str()) == Some("vectolith-capabilities") {
                if value.get("error").is_some() {
                    bail!("QMP capability negotiation failed: {value}");
                }
                break;
            }
        }

        let request_id = request
            .get("id")
            .and_then(|v| v.as_str())
            .unwrap_or("vectolith-request")
            .to_owned();
        let mut request = request;
        request["id"] = serde_json::Value::String(request_id.clone());
        let payload = serde_json::to_vec(&request)?;
        reader.get_mut().write_all(&payload).await?;
        reader.get_mut().write_all(b"\n").await?;
        loop {
            line.clear();
            if reader.read_line(&mut line).await? == 0 {
                bail!("QMP closed before command response");
            }
            let value: serde_json::Value = serde_json::from_str(&line)?;
            if value.get("id").and_then(|v| v.as_str()) != Some(&request_id) {
                continue;
            }
            if value.get("error").is_some() {
                bail!("QMP command failed: {value}");
            }
            return Ok(value);
        }
    }

    pub async fn qmp_command(socket: &Path, command: &str) -> Result<serde_json::Value> {
        if !matches!(
            command,
            "query-status" | "query-block" | "system_powerdown" | "quit"
        ) {
            bail!("QMP command is not permitted by the runtime: {command}");
        }
        Self::qmp_request(socket, serde_json::json!({"execute": command})).await
    }

    fn validate_device_id(id: &str) -> Result<()> {
        if id.is_empty()
            || id.len() > 48
            || !id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        {
            bail!("device ID must be 1-48 ASCII letters, digits, '-' or '_'");
        }
        Ok(())
    }

    /// Attach a QCOW2 disk to a running VM as a VirtIO block device.
    pub async fn attach_disk(socket: &Path, disk: &Path, device_id: &str) -> Result<()> {
        Self::validate_device_id(device_id)?;
        if !disk.is_absolute() {
            bail!("disk path must be absolute");
        }
        if !disk.is_file() {
            bail!("disk image does not exist: {}", disk.display());
        }
        let info = tokio::process::Command::new("qemu-img")
            .arg("info")
            .arg("--output=json")
            .arg(disk)
            .output()
            .await
            .context("executing qemu-img info")?;
        if !info.status.success() {
            bail!(
                "qemu-img info failed: {}",
                String::from_utf8_lossy(&info.stderr).trim()
            );
        }
        let metadata: serde_json::Value = serde_json::from_slice(&info.stdout)?;
        if metadata.get("format").and_then(|v| v.as_str()) != Some("qcow2") {
            bail!("only QCOW2 disks can be hot-attached");
        }

        let node_name = format!("vectolith_{device_id}");
        let filename = disk.to_str().context("disk path is not valid UTF-8")?;
        Self::qmp_request(
            socket,
            serde_json::json!({
                "execute": "blockdev-add",
                "arguments": {
                    "node-name": node_name,
                    "driver": "qcow2",
                    "file": {"driver": "file", "filename": filename}
                }
            }),
        )
        .await
        .context("adding QCOW2 block node")?;

        if let Err(error) = Self::qmp_request(
            socket,
            serde_json::json!({
                "execute": "device_add",
                "arguments": {
                    "driver": "virtio-blk-pci",
                    "drive": node_name,
                    "id": device_id
                }
            }),
        )
        .await
        {
            let _ = Self::qmp_request(
                socket,
                serde_json::json!({
                    "execute": "blockdev-del",
                    "arguments": {"node-name": node_name}
                }),
            )
            .await;
            return Err(error).context("adding VirtIO block device");
        }
        Ok(())
    }

    /// Detach a VirtIO disk and wait until QEMU confirms device removal.
    pub async fn detach_disk(socket: &Path, device_id: &str, timeout: Duration) -> Result<()> {
        Self::validate_device_id(device_id)?;
        let stream = UnixStream::connect(socket)
            .await
            .context("cannot connect to QMP socket")?;
        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        reader
            .read_line(&mut line)
            .await
            .context("reading QMP greeting")?;
        reader
            .get_mut()
            .write_all(b"{\"execute\":\"qmp_capabilities\",\"id\":\"vectolith-capabilities\"}\n")
            .await?;
        loop {
            line.clear();
            if reader.read_line(&mut line).await? == 0 {
                bail!("QMP closed during capability negotiation");
            }
            let value: serde_json::Value = serde_json::from_str(&line)?;
            if value.get("id").and_then(|v| v.as_str()) == Some("vectolith-capabilities") {
                break;
            }
        }

        reader
            .get_mut()
            .write_all(
                serde_json::to_string(&serde_json::json!({
                    "execute": "device_del",
                    "arguments": {"id": device_id},
                    "id": "vectolith-device-del"
                }))?
                .as_bytes(),
            )
            .await?;
        reader.get_mut().write_all(b"\n").await?;

        let deadline = Instant::now() + timeout;
        let mut command_accepted = false;
        let mut device_removed = false;
        while Instant::now() < deadline && !device_removed {
            line.clear();
            let remaining = deadline.saturating_duration_since(Instant::now());
            let read = tokio::time::timeout(remaining, reader.read_line(&mut line)).await;
            let count = match read {
                Ok(Ok(count)) => count,
                Ok(Err(error)) => return Err(error.into()),
                Err(_) => break,
            };
            if count == 0 {
                bail!("QMP closed while waiting for device removal");
            }
            let value: serde_json::Value = serde_json::from_str(&line)?;
            if value.get("id").and_then(|v| v.as_str()) == Some("vectolith-device-del") {
                if value.get("error").is_some() {
                    bail!("QMP rejected device removal: {value}");
                }
                command_accepted = true;
            }
            if value.get("event").and_then(|v| v.as_str()) == Some("DEVICE_DELETED")
                && value.pointer("/data/device").and_then(|v| v.as_str()) == Some(device_id)
            {
                device_removed = true;
            }
        }
        if !command_accepted {
            bail!("QMP did not acknowledge device removal for {device_id}");
        }
        if !device_removed {
            bail!("timed out waiting for QEMU DEVICE_DELETED event for {device_id}");
        }

        let node_name = format!("vectolith_{device_id}");
        Self::qmp_request(
            socket,
            serde_json::json!({
                "execute": "blockdev-del",
                "arguments": {"node-name": node_name}
            }),
        )
        .await
        .context("removing detached block node")?;
        Ok(())
    }

    /// Ask the guest OS to shut down, then verify that the matching QEMU
    /// process exits. A timeout leaves the VM in a recoverable stopping state.
    pub async fn graceful_shutdown(
        pidfile: &Path,
        qmp_socket: &Path,
        timeout: Duration,
    ) -> Result<()> {
        if !Self::is_running(pidfile, qmp_socket)? {
            let _ = fs::remove_file(pidfile);
            let _ = fs::remove_file(qmp_socket);
            return Ok(());
        }
        Self::qmp_command(qmp_socket, "system_powerdown").await?;
        Self::wait_for_exit(pidfile, qmp_socket, timeout).await
    }

    /// Explicitly terminate QEMU through QMP. This is a forced VM power-off,
    /// not a guest OS shutdown; callers must make this distinction clear.
    pub async fn force_stop(pidfile: &Path, qmp_socket: &Path, timeout: Duration) -> Result<()> {
        if !Self::is_running(pidfile, qmp_socket)? {
            let _ = fs::remove_file(pidfile);
            let _ = fs::remove_file(qmp_socket);
            return Ok(());
        }
        Self::qmp_command(qmp_socket, "quit").await?;
        Self::wait_for_exit(pidfile, qmp_socket, timeout).await
    }
}
