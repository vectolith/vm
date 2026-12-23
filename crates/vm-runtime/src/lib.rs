pub mod cgroup;
pub mod platform;
pub mod qmp_inventory;
pub mod recovery;
pub mod startup;

use crate::platform::{
    HostArch, QemuConfig, build_qemu_argv, format_argv, kvm_gate, resolve_emulator_from_path,
    resolve_firmware_pair,
};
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
use vm_core::{GuestArchitecture, VmConfig};

fn yaml_single_quoted(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

fn valid_cloud_init_hostname(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 253
        && value.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && label.as_bytes()[0].is_ascii_alphanumeric()
                && label.as_bytes()[label.len() - 1].is_ascii_alphanumeric()
                && label
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        })
}

fn valid_cloud_init_username(value: &str) -> bool {
    let bytes = value.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= 32
        && (bytes[0].is_ascii_lowercase() || bytes[0] == b'_')
        && bytes[1..].iter().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(*byte, b'_' | b'-')
        })
}

fn valid_cloud_init_override(contents: &str) -> bool {
    contents
        .lines()
        .next()
        .unwrap_or_default()
        .trim_end_matches('\r')
        == "#cloud-config"
}

fn validate_authorized_key_line(key: &str) -> Result<()> {
    if key.is_empty()
        || key.contains('\n')
        || key.contains('\r')
        || key.chars().any(char::is_control)
    {
        bail!("SSH authorized key must be a single printable line");
    }
    let mut fields = key.split_whitespace();
    let key_type = fields.next().unwrap_or_default();
    let key_data = fields.next().unwrap_or_default();
    if !(key_type.starts_with("ssh-")
        || key_type.starts_with("ecdsa-")
        || key_type.starts_with("sk-"))
        || key_data.is_empty()
        || !key_data
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'/' | b'='))
    {
        bail!("SSH authorized key has an invalid key type or base64 payload");
    }
    Ok(())
}

fn render_generated_cloud_config(hostname: &str, user: &str, keys: &[String]) -> Result<String> {
    let mut key_lines = String::new();
    for key in keys {
        let key = key.trim();
        if key.is_empty() {
            continue;
        }
        validate_authorized_key_line(key)?;
        key_lines.push_str(&format!("      - {}\n", yaml_single_quoted(key)));
    }
    let authorized_keys = if key_lines.is_empty() {
        "    ssh_authorized_keys: []\n".to_owned()
    } else {
        format!("    ssh_authorized_keys:\n{key_lines}")
    };
    Ok(format!(
        "#cloud-config\nhostname: {}\nmanage_etc_hosts: true\nssh_pwauth: false\ngrowpart:\n  mode: auto\n  devices: ['/']\n  ignore_growroot_disabled: false\nresize_rootfs: true\nusers:\n  - name: {}\n    shell: /bin/bash\n    sudo: ALL=(ALL) NOPASSWD:ALL\n    lock_passwd: true\n{}runcmd:\n  - [ systemctl, enable, --now, ssh ]\n",
        yaml_single_quoted(hostname),
        yaml_single_quoted(user),
        authorized_keys
    ))
}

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
    pub fn dry_run(&self, config: &VmConfig, qmp_socket: &Path, pidfile: &Path) -> Result<String> {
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

        let emulator = resolve_emulator_from_path(self.arch).map_err(anyhow::Error::new)?;
        let (firmware, _firmware_vars_template) =
            resolve_firmware_pair(self.arch).map_err(anyhow::Error::new)?;
        let firmware_vars = pidfile.with_extension("vars.fd");
        let console_log = Self::console_log_path(pidfile);
        let virtio_console_log = Self::virtio_console_log_path(pidfile);
        let seed_path = pidfile.with_extension("seed.iso");
        let seed = if config.cloud_init.enabled || config.cloud_init.user_data_file.is_some() {
            Some(seed_path.as_path())
        } else {
            None
        };
        let qemu = QemuConfig {
            arch: self.arch,
            emulator: &emulator,
            firmware: &firmware,
            firmware_vars: &firmware_vars,
            disk: &config.storage.disk,
            seed,
            serial_log: &console_log,
            virtio_console_log: &virtio_console_log,
            memory_mib: config.hardware.memory_mb,
            cpus: config.hardware.cpus,
            ssh_host_port: config.network.ssh_host_port,
            network_mode: &config.network.mode,
            tap_interface: config.network.tap_interface.as_deref(),
            qmp_socket,
            pidfile,
            name: &config.vm.name,
        };
        Ok(format_argv(&build_qemu_argv(&qemu)))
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
        kvm_gate(Path::new("/dev/kvm")).map_err(anyhow::Error::new)?;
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
        let emulator = resolve_emulator_from_path(self.arch).map_err(anyhow::Error::new)?;
        let (firmware, firmware_vars_template) =
            resolve_firmware_pair(self.arch).map_err(anyhow::Error::new)?;
        Self::verify_backing_image_integrity(&config.storage.disk)?;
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
        let firmware_vars_size = fs::metadata(&firmware_vars_template)
            .context("inspecting the host UEFI variable-store template")?
            .len();
        match fs::symlink_metadata(&firmware_vars_path) {
            Ok(metadata)
                if metadata.file_type().is_file() && metadata.len() == firmware_vars_size => {}
            Ok(metadata) if metadata.file_type().is_file() => bail!(
                "per-VM UEFI variable store has the wrong size at {}: expected {} bytes, found {}",
                firmware_vars_path.display(),
                firmware_vars_size,
                metadata.len()
            ),
            Ok(_) => bail!(
                "UEFI variable store is not a regular file: {}",
                firmware_vars_path.display()
            ),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                match fs::copy(&firmware_vars_template, &firmware_vars_path) {
                    Ok(copied) if copied == firmware_vars_size => {}
                    Ok(copied) => {
                        let _ = fs::remove_file(&firmware_vars_path);
                        bail!(
                            "copied UEFI variable store has the wrong size: expected {} bytes, copied {}",
                            firmware_vars_size,
                            copied
                        );
                    }
                    Err(error) => {
                        let _ = fs::remove_file(&firmware_vars_path);
                        return Err(error).with_context(|| {
                            format!(
                                "creating per-VM UEFI variable store at {}",
                                firmware_vars_path.display()
                            )
                        });
                    }
                }
            }
            Err(error) => return Err(error).context("inspecting per-VM UEFI variable store"),
        }
        let seed = if config.cloud_init.enabled || config.cloud_init.user_data_file.is_some() {
            Some(Self::write_cloud_init_seed(config, pidfile)?)
        } else {
            None
        };
        let console_log = Self::console_log_path(pidfile);
        let virtio_console_log = Self::virtio_console_log_path(pidfile);
        let qemu = QemuConfig {
            arch: self.arch,
            emulator: &emulator,
            firmware: &firmware,
            firmware_vars: &firmware_vars_path,
            disk: &config.storage.disk,
            seed: seed.as_deref(),
            serial_log: &console_log,
            virtio_console_log: &virtio_console_log,
            memory_mib: config.hardware.memory_mb,
            cpus: config.hardware.cpus,
            ssh_host_port: config.network.ssh_host_port,
            network_mode: &config.network.mode,
            tap_interface: config.network.tap_interface.as_deref(),
            qmp_socket,
            pidfile,
            name: &config.vm.name,
        };
        let mut argv = build_qemu_argv(&qemu);
        let program = argv.remove(0);
        let mut command = Command::new(program);
        command.args(argv);

        // The child reports which errno stopped the cgroup migration so the
        // failure is reported as what it is instead of a bare exec error. The
        // report travels over a pipe: the child is forked from a multi-threaded
        // process, so shared atomics written in the child are copy-on-write
        // private and would never be visible to the parent.
        let mut cgroup_pipe = None;
        if let Some(cgroup) = cgroup {
            let control_path = std::ffi::CString::new(
                cgroup
                    .path()
                    .join("cgroup.procs")
                    .as_os_str()
                    .as_encoded_bytes(),
            )?;
            let cgroup_path = cgroup.path().to_path_buf();
            let mut fds = [0 as libc::c_int; 2];
            let pipe_result =
                unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC | libc::O_NONBLOCK) };
            if pipe_result != 0 {
                return Err(std::io::Error::last_os_error())
                    .context("creating cgroup migration error pipe");
            }
            let (read_fd, write_fd) = (fds[0], fds[1]);
            unsafe {
                command.pre_exec(move || {
                    let report = |errno: libc::c_int| {
                        let bytes = errno.to_ne_bytes();
                        let _ = libc::write(write_fd, bytes.as_ptr().cast(), bytes.len());
                    };
                    let fd = libc::open(control_path.as_ptr(), libc::O_WRONLY | libc::O_CLOEXEC);
                    if fd < 0 {
                        let error = std::io::Error::last_os_error();
                        report(error.raw_os_error().unwrap_or(libc::EIO));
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
                        report(error.raw_os_error().unwrap_or(libc::EIO));
                        return Err(error);
                    }
                    Ok(())
                });
            }
            cgroup_pipe = Some((read_fd, write_fd, cgroup_path));
        }
        let status_result = command.status();
        let cgroup_report = cgroup_pipe.as_ref().and_then(|(read_fd, write_fd, _)| {
            let mut bytes = [0u8; 4];
            let n = unsafe { libc::read(*read_fd, bytes.as_mut_ptr().cast(), bytes.len()) };
            unsafe {
                libc::close(*read_fd);
                libc::close(*write_fd);
            }
            (n == 4).then(|| i32::from_ne_bytes(bytes))
        });
        let status = status_result.map_err(|error| match (&cgroup_pipe, cgroup_report) {
            (Some((_, _, cgroup_path)), Some(errno)) => {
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

    fn verify_backing_image_integrity(disk: &Path) -> Result<()> {
        Self::verify_backing_image_integrity_with_qemu_img(disk, Path::new("qemu-img"))
    }

    fn verify_backing_image_integrity_with_qemu_img(disk: &Path, qemu_img: &Path) -> Result<()> {
        let integrity_path = disk.with_extension("backing.sha256");
        let integrity_metadata = match fs::symlink_metadata(&integrity_path) {
            Ok(metadata) if metadata.file_type().is_file() => Some(metadata),
            Ok(_) => bail!(
                "backing-image integrity metadata is not a regular file: {}",
                integrity_path.display()
            ),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => {
                return Err(error).with_context(|| {
                    format!(
                        "inspecting backing-image integrity metadata {}",
                        integrity_path.display()
                    )
                });
            }
        };

        let output = Command::new(qemu_img)
            .arg("info")
            .arg("--output=json")
            .arg(disk)
            .output()
            .context("failed to inspect the boot disk; install qemu-utils")?;
        if !output.status.success() {
            bail!(
                "qemu-img info failed while verifying backing image: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
        let info: serde_json::Value = serde_json::from_slice(&output.stdout)
            .context("parsing qemu-img backing-image metadata")?;
        let backing_name = info
            .get("backing-filename")
            .and_then(serde_json::Value::as_str);

        let Some(_) = integrity_metadata else {
            if backing_name.is_some() {
                bail!(
                    "QCOW2 disk has a backing image but no published checksum metadata at {}; use vectolith-vm create-overlay or the managed-image catalog",
                    integrity_path.display()
                );
            }
            return Ok(());
        };
        let backing_name = backing_name.context(
            "backing-image integrity metadata exists but the QCOW2 disk has no backing file",
        )?;
        let contents = fs::read_to_string(&integrity_path)
            .with_context(|| format!("reading {}", integrity_path.display()))?;
        let mut lines = contents.lines();
        let expected_backing = PathBuf::from(
            lines
                .next()
                .context("backing-image metadata is missing its path")?,
        );
        let expected_sha256 = lines
            .next()
            .context("backing-image metadata is missing its SHA-256 digest")?
            .trim();
        if !expected_backing.is_absolute()
            || expected_sha256.len() != 64
            || !expected_sha256.bytes().all(|byte| byte.is_ascii_hexdigit())
        {
            bail!(
                "backing-image integrity metadata is malformed: {}",
                integrity_path.display()
            );
        }

        let backing_path = PathBuf::from(backing_name);
        let backing_path = if backing_path.is_absolute() {
            backing_path
        } else {
            disk.parent()
                .unwrap_or_else(|| Path::new("."))
                .join(backing_path)
        };
        let expected_backing = expected_backing
            .canonicalize()
            .context("resolving expected backing image")?;
        let backing_path = backing_path
            .canonicalize()
            .context("resolving actual QCOW2 backing image")?;
        if backing_path != expected_backing {
            bail!(
                "QCOW2 backing path changed: expected {}, found {}",
                expected_backing.display(),
                backing_path.display()
            );
        }

        let actual_sha256 = vm_state::sha256_file(&backing_path)?;
        if !actual_sha256.eq_ignore_ascii_case(expected_sha256) {
            bail!(
                "cloud-image checksum mismatch for {}; refusing to boot",
                backing_path.display()
            );
        }
        Ok(())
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
        if !valid_cloud_init_hostname(&hostname) {
            bail!("cloud-init hostname must contain valid DNS hostname labels");
        }
        let instance_id = config
            .cloud_init
            .instance_id
            .clone()
            .filter(|value| !value.trim().is_empty())
            .unwrap_or_else(|| config.vm.uuid.to_string());
        if instance_id.len() > 255
            || !instance_id.bytes().all(|byte| {
                byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b':')
            })
        {
            bail!("cloud-init instance-id contains unsupported characters");
        }
        let meta_data = format!(
            "instance-id: {}\nlocal-hostname: {}\n",
            yaml_single_quoted(&instance_id),
            yaml_single_quoted(&hostname)
        );
        let user_data = if let Some(path) = &config.cloud_init.user_data_file {
            if !path.is_absolute() {
                bail!(
                    "cloud-init override path must be absolute: {}",
                    path.display()
                );
            }
            let metadata = fs::symlink_metadata(path)
                .with_context(|| format!("inspecting cloud-init override {}", path.display()))?;
            if !metadata.file_type().is_file() {
                bail!(
                    "cloud-init override must be a regular file: {}",
                    path.display()
                );
            }
            let contents = fs::read_to_string(path)
                .with_context(|| format!("reading cloud-init override {}", path.display()))?;
            if !valid_cloud_init_override(&contents) {
                bail!("cloud-init override must begin with #cloud-config");
            }
            contents
        } else {
            let user = config.cloud_init.user_or_default();
            if !valid_cloud_init_username(&user) {
                bail!("cloud-init user must be a valid Linux account name");
            }
            render_generated_cloud_config(&hostname, &user, &config.cloud_init.ssh_authorized_keys)?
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
            .context("executing qemu-img info; install the qemu-utils package")?;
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

#[cfg(test)]
mod cloud_init_tests {
    use super::*;

    #[test]
    fn boot_integrity_check_rejects_a_modified_cloud_backing_image() {
        use std::os::unix::fs::PermissionsExt;

        let directory =
            std::env::temp_dir().join(format!("vm-runtime-integrity-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&directory);
        std::fs::create_dir_all(&directory).unwrap();

        let disk = directory.join("guest.qcow2");
        let backing = directory.join("ubuntu-base.qcow2");
        let qemu_img = directory.join("qemu-img");
        std::fs::write(&disk, b"overlay").unwrap();
        std::fs::write(&backing, b"modified backing image").unwrap();
        let backing_path = backing.canonicalize().unwrap();
        std::fs::write(
            &qemu_img,
            format!(
                "#!/bin/sh\nprintf '%s\\n' '{{\"backing-filename\":\"{}\"}}'\n",
                backing_path.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&qemu_img, std::fs::Permissions::from_mode(0o755)).unwrap();

        let integrity_path = disk.with_extension("backing.sha256");
        std::fs::write(
            integrity_path,
            format!("{}\n{}\n", backing_path.display(), "0".repeat(64)),
        )
        .unwrap();

        let error = Runtime::verify_backing_image_integrity_with_qemu_img(&disk, &qemu_img)
            .unwrap_err()
            .to_string();
        assert!(error.contains("cloud-image checksum mismatch"), "{error}");

        let _ = std::fs::remove_dir_all(directory);
    }

    #[test]
    fn cloud_init_hostname_and_username_validation_is_strict() {
        assert!(valid_cloud_init_hostname("runner-01.example.internal"));
        assert!(!valid_cloud_init_hostname("bad host"));
        assert!(!valid_cloud_init_hostname("bad..host"));
        assert!(valid_cloud_init_username("runner"));
        assert!(valid_cloud_init_username("_worker-1"));
        assert!(!valid_cloud_init_username("Runner"));
        assert!(!valid_cloud_init_username("runner:root"));
    }

    #[test]
    fn cloud_init_override_requires_the_exact_header_line() {
        assert!(valid_cloud_init_override("#cloud-config\nusers: []\n"));
        assert!(valid_cloud_init_override("#cloud-config\r\nusers: []\r\n"));
        assert!(!valid_cloud_init_override("  #cloud-config\nusers: []\n"));
        assert!(!valid_cloud_init_override(
            "#cloud-config-extra\nusers: []\n"
        ));
    }

    #[test]
    fn yaml_scalars_are_single_quoted_and_escaped() {
        assert_eq!(yaml_single_quoted("runner's vm"), "'runner''s vm'");
    }

    #[test]
    fn generated_cloud_config_emits_a_valid_empty_key_list() {
        let config = render_generated_cloud_config("vm-runner", "runner", &[]).unwrap();
        assert!(config.contains("    ssh_authorized_keys: []\nruncmd:"));
        assert!(config.contains("  - name: 'runner'"));
        assert!(config.contains("resize_rootfs: true"));
    }

    #[test]
    fn generated_cloud_config_quotes_authorized_keys() {
        let keys = vec!["ssh-ed25519 QUJDREVGR0g= runner".to_owned()];
        let config = render_generated_cloud_config("vm-runner", "runner", &keys).unwrap();
        assert!(
            config
                .contains("    ssh_authorized_keys:\n      - 'ssh-ed25519 QUJDREVGR0g= runner'\n")
        );
    }

    #[test]
    fn authorized_key_validation_rejects_multiline_yaml_injection() {
        assert!(validate_authorized_key_line("ssh-ed25519 QUJDREVGR0g= runner").is_ok());
        assert!(validate_authorized_key_line("ssh-ed25519 QUJDREVGR0g=\\nruncmd:").is_err());
        assert!(validate_authorized_key_line("ssh-ed25519 not-base64! runner").is_err());
    }
}
