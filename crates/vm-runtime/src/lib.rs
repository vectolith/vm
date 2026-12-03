use anyhow::{bail, Context, Result};
use std::{path::Path, process::Command};
use tokio::{io::{AsyncBufReadExt, AsyncWriteExt, BufReader}, net::UnixStream, time::{sleep, Duration}};
use vm_core::VmConfig;

#[derive(Debug, Clone)]
pub struct Runtime { qemu_binary: String }

impl Default for Runtime {
    fn default() -> Self { Self { qemu_binary: "qemu-system-x86_64".into() } }
}

impl Runtime {
    pub fn start(&self, config: &VmConfig, qmp_socket: &Path, pidfile: &Path) -> Result<()> {
        config.validate_for_initial_backend()?;
        if !Path::new("/dev/kvm").exists() { bail!("KVM unavailable: /dev/kvm does not exist"); }
        if !config.storage.disk.is_file() { bail!("virtual disk does not exist: {}", config.storage.disk.display()); }
        if qmp_socket.exists() || pidfile.exists() { bail!("runtime artifacts already exist; inspect before retrying"); }

        if let Some(parent) = qmp_socket.parent() { std::fs::create_dir_all(parent)?; }
        if let Some(parent) = pidfile.parent() { std::fs::create_dir_all(parent)?; }

        let drive = format!("file={},format=qcow2,if=virtio", config.storage.disk.display());
        let qmp = format!("unix:{},server=on,wait=off", qmp_socket.display());
        let status = Command::new(&self.qemu_binary)
            .arg("-name").arg(&config.vm.name)
            .arg("-machine").arg("q35,accel=kvm")
            .arg("-cpu").arg("host")
            .arg("-smp").arg(config.hardware.cpus.to_string())
            .arg("-m").arg(config.hardware.memory_mb.to_string())
            .arg("-drive").arg(drive)
            .arg("-qmp").arg(qmp)
            .arg("-daemonize")
            .arg("-pidfile").arg(pidfile)
            .status().context("failed to execute QEMU")?;
        if !status.success() { bail!("QEMU exited unsuccessfully"); }
        Ok(())
    }

    pub async fn qmp_command(socket: &Path, command: &str) -> Result<serde_json::Value> {
        let stream = UnixStream::connect(socket).await.context("cannot connect to QMP socket")?;
        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        reader.read_line(&mut line).await.context("reading QMP greeting")?;
        line.clear();
        reader.get_mut().write_all(b"{\"execute\":\"qmp_capabilities\"}\n").await?;

        loop {
            line.clear();
            if reader.read_line(&mut line).await? == 0 { bail!("QMP closed during negotiation"); }
            let value: serde_json::Value = serde_json::from_str(&line)?;
            if value.get("error").is_some() { bail!("QMP negotiation error: {value}"); }
            if value.get("return").is_some() { break; }
        }

        let request = serde_json::json!({"execute": command}).to_string() + "\n";
        reader.get_mut().write_all(request.as_bytes()).await?;
        loop {
            line.clear();
            if reader.read_line(&mut line).await? == 0 { bail!("QMP closed before response"); }
            let value: serde_json::Value = serde_json::from_str(&line)?;
            if value.get("error").is_some() { bail!("QMP command error: {value}"); }
            if value.get("return").is_some() { return Ok(value); }
        }
    }

    pub async fn wait_for_socket(socket: &Path, attempts: usize) -> Result<()> {
        for _ in 0..attempts {
            if socket.exists() { return Ok(()); }
            sleep(Duration::from_millis(100)).await;
        }
        bail!("QMP socket did not become available")
    }
}
