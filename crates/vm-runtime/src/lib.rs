use anyhow::{bail, Context, Result};
use std::{
    fs,
    path::Path,
    process::Command,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::UnixStream,
    time::{sleep, Duration, Instant},
};
use vm_core::VmConfig;

#[derive(Debug, Clone)]
pub struct Runtime {
    qemu_binary: String,
}

impl Default for Runtime {
    fn default() -> Self {
        Self { qemu_binary: "qemu-system-x86_64".into() }
    }
}

impl Runtime {
    pub fn start(&self, config: &VmConfig, qmp_socket: &Path, pidfile: &Path) -> Result<()> {
        config.validate_for_initial_backend()?;
        if !Path::new("/dev/kvm").exists() {
            bail!("KVM unavailable: /dev/kvm does not exist");
        }
        if !config.storage.disk.is_file() {
            bail!("virtual disk does not exist: {}", config.storage.disk.display());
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

        if let Some(parent) = qmp_socket.parent().filter(|path| !path.as_os_str().is_empty()) {
            fs::create_dir_all(parent)?;
        }
        if let Some(parent) = pidfile.parent().filter(|path| !path.as_os_str().is_empty()) {
            fs::create_dir_all(parent)?;
        }

        let drive = format!("file={},format=qcow2,if=virtio", config.storage.disk.display());
        let qmp = format!("unix:{},server=on,wait=off", qmp_socket.display());
        let status = Command::new(&self.qemu_binary)
            .arg("-name").arg(&config.vm.name)
            .arg("-machine").arg("q35,accel=kvm")
            .arg("-cpu").arg("host")
            .arg("-smp").arg(config.hardware.cpus.to_string())
            .arg("-m").arg(config.hardware.memory_mb.to_string())
            .arg("-drive").arg(drive)
            .arg("-qmp").arg(&qmp)
            .arg("-daemonize")
            .arg("-pidfile").arg(pidfile)
            .status()
            .context("failed to execute QEMU")?;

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
        let pid: u32 = pid_text.trim().parse().context("invalid PID in QEMU pidfile")?;
        let cmdline_path = format!("/proc/{pid}/cmdline");
        let cmdline = match fs::read(&cmdline_path) {
            Ok(value) => value,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(error).context("reading QEMU process command line"),
        };
        let expected_qmp = format!("unix:{},server=on,wait=off", qmp_socket.display());
        let args: Vec<&[u8]> = cmdline.split(|byte| *byte == 0).collect();
        let is_qemu = args.iter().any(|arg| {
            arg.starts_with(b"qemu-system-")
                || arg.windows(b"qemu-system-".len()).any(|window| window == b"qemu-system-")
        });
        let has_socket = args.iter().any(|arg| *arg == expected_qmp.as_bytes());
        if !is_qemu || !has_socket {
            bail!("PID file does not identify the expected QEMU process for {}", qmp_socket.display());
        }
        Ok(true)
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

    pub async fn wait_for_exit(
        pidfile: &Path,
        qmp_socket: &Path,
        timeout: Duration,
    ) -> Result<()> {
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

    pub async fn qmp_command(socket: &Path, command: &str) -> Result<serde_json::Value> {
        if !matches!(command, "query-status" | "system_powerdown" | "quit") {
            bail!("QMP command is not permitted by the runtime: {command}");
        }
        let stream = UnixStream::connect(socket)
            .await
            .context("cannot connect to QMP socket")?;
        let mut reader = BufReader::new(stream);
        let mut line = String::new();

        reader.read_line(&mut line).await.context("reading QMP greeting")?;
        line.clear();
        reader.get_mut()
            .write_all(b"{\"execute\":\"qmp_capabilities\"}\n")
            .await?;

        loop {
            line.clear();
            if reader.read_line(&mut line).await? == 0 {
                bail!("QMP closed during capability negotiation");
            }
            let value: serde_json::Value = serde_json::from_str(&line)?;
            if value.get("error").is_some() {
                bail!("QMP negotiation error: {value}");
            }
            if value.get("return").is_some() {
                break;
            }
        }

        let request = serde_json::json!({"execute": command}).to_string() + "\n";
        reader.get_mut().write_all(request.as_bytes()).await?;
        loop {
            line.clear();
            if reader.read_line(&mut line).await? == 0 {
                bail!("QMP closed before command response");
            }
            let value: serde_json::Value = serde_json::from_str(&line)?;
            if value.get("error").is_some() {
                bail!("QMP command error: {value}");
            }
            if value.get("return").is_some() {
                return Ok(value);
            }
        }
    }


    async fn qmp_execute(
        socket: &Path,
        command: &str,
        arguments: serde_json::Value,
    ) -> Result<serde_json::Value> {
        if !matches!(command, "query-status" | "system_powerdown" | "quit" |
            "blockdev-add" | "blockdev-del" | "device_add" | "device_del") {
            bail!("QMP command is not permitted by the runtime: {command}");
        }
        let stream = UnixStream::connect(socket).await.context("cannot connect to QMP socket")?;
        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        reader.read_line(&mut line).await.context("reading QMP greeting")?;
        line.clear();
        reader.get_mut().write_all(b"{\"execute\":\"qmp_capabilities\"}\n").await?;
        loop {
            line.clear();
            if reader.read_line(&mut line).await? == 0 { bail!("QMP closed during capability negotiation"); }
            let value: serde_json::Value = serde_json::from_str(&line)?;
            if value.get("error").is_some() { bail!("QMP negotiation error: {value}"); }
            if value.get("return").is_some() { break; }
        }
        let request = serde_json::json!({"execute": command, "arguments": arguments}).to_string() + "\n";
        reader.get_mut().write_all(request.as_bytes()).await?;
        loop {
            line.clear();
            if reader.read_line(&mut line).await? == 0 { bail!("QMP closed before command response"); }
            let value: serde_json::Value = serde_json::from_str(&line)?;
            if value.get("error").is_some() { bail!("QMP command error: {value}"); }
            if value.get("return").is_some() { return Ok(value); }
        }
    }

    fn validate_device_id(value: &str) -> Result<()> {
        if value.is_empty() || value.len() > 48 ||
            !value.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_') {
            bail!("device ID must be 1-48 ASCII letters, digits, '-' or '_'");
        }
        Ok(())
    }

    /// Attach an additional QCOW2 disk to a running VM using QMP.
    pub async fn attach_disk(socket: &Path, disk: &Path, device_id: &str) -> Result<()> {
        Self::validate_device_id(device_id)?;
        if !disk.is_absolute() || !disk.is_file() { bail!("attached disk must be an existing absolute path"); }
        let canonical = fs::canonicalize(disk)?;
        let node = format!("node_{device_id}");
        Self::qmp_execute(socket, "blockdev-add", serde_json::json!({
            "node-name": node,
            "driver": "qcow2",
            "file": {"driver": "file", "filename": canonical}
        })).await?;
        if let Err(error) = Self::qmp_execute(socket, "device_add", serde_json::json!({
            "driver": "virtio-blk-pci",
            "drive": node,
            "id": device_id
        })).await {
            let _ = Self::qmp_execute(socket, "blockdev-del", serde_json::json!({"node-name": node})).await;
            return Err(error);
        }
        Ok(())
    }

    /// Request removal of an attached VirtIO disk. QEMU completes device
    /// removal asynchronously; the caller must wait for DEVICE_DELETED before
    /// considering the device fully detached.
    pub async fn detach_disk(socket: &Path, device_id: &str) -> Result<()> {
        Self::validate_device_id(device_id)?;
        Self::qmp_execute(socket, "device_del", serde_json::json!({"id": device_id})).await?;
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
