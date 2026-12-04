pub mod tenancy;
pub use tenancy::{
    Application, ApplicationId, Instance, InstanceId, InstanceOwnership, InstanceSpec,
    InstanceState, ManagedImage, OperationId, ResourceProfile, TenancyError, Tenant, TenantId,
    WorkloadId, WorkloadIdentity, WorkloadKind,
};

use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use thiserror::Error;
use uuid::Uuid;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VmConfig {
    pub vm: VmIdentity,
    pub hardware: HardwareConfig,
    pub storage: StorageConfig,
    #[serde(default)]
    pub firmware: FirmwareConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VmIdentity {
    pub name: String,
    pub uuid: Uuid,
    pub architecture: GuestArchitecture,
    pub guest_os: GuestOs,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum GuestArchitecture {
    X86_64,
    Aarch64,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum GuestOs {
    Linux,
    Windows,
    Macos,
    Other,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HardwareConfig {
    pub cpus: u32,
    pub memory_mb: u32,
    #[serde(default = "default_machine")]
    pub machine: String,
    #[serde(default = "default_acceleration")]
    pub acceleration: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StorageConfig {
    pub disk: PathBuf,
    #[serde(default = "default_disk_format")]
    pub format: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FirmwareConfig {
    #[serde(default = "default_firmware")]
    pub kind: String,
    #[serde(default)]
    pub secure_boot: bool,
}

fn default_machine() -> String {
    "q35".into()
}
fn default_acceleration() -> String {
    "kvm".into()
}
fn default_disk_format() -> String {
    "qcow2".into()
}
fn default_firmware() -> String {
    "bios".into()
}

impl Default for FirmwareConfig {
    fn default() -> Self {
        Self {
            kind: default_firmware(),
            secure_boot: false,
        }
    }
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum ConfigError {
    #[error("VM name cannot be empty")]
    EmptyName,
    #[error("CPU and memory allocations must be positive")]
    InvalidResources,
    #[error("unsupported architecture for the initial backend")]
    UnsupportedArchitecture,
    #[error("unsupported acceleration mode")]
    UnsupportedAcceleration,
    #[error("unsupported machine type")]
    UnsupportedMachine,
    #[error("only qcow2 disks are supported")]
    UnsupportedDiskFormat,
    #[error("disk path must be absolute")]
    DiskPathNotAbsolute,
    #[error("macOS guests require a compliant Apple-hardware backend")]
    MacosBackendUnavailable,
}

impl VmConfig {
    pub fn validate_for_initial_backend(&self) -> Result<(), ConfigError> {
        if self.vm.name.trim().is_empty() {
            return Err(ConfigError::EmptyName);
        }
        if self.hardware.cpus == 0 || self.hardware.memory_mb == 0 {
            return Err(ConfigError::InvalidResources);
        }
        if self.vm.architecture != GuestArchitecture::X86_64 {
            return Err(ConfigError::UnsupportedArchitecture);
        }
        if self.hardware.acceleration != "kvm" {
            return Err(ConfigError::UnsupportedAcceleration);
        }
        if self.hardware.machine != "q35" {
            return Err(ConfigError::UnsupportedMachine);
        }
        if self.storage.format != "qcow2" {
            return Err(ConfigError::UnsupportedDiskFormat);
        }
        if !self.storage.disk.is_absolute() {
            return Err(ConfigError::DiskPathNotAbsolute);
        }
        if self.vm.guest_os == GuestOs::Macos {
            return Err(ConfigError::MacosBackendUnavailable);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> VmConfig {
        VmConfig {
            vm: VmIdentity {
                name: "test".into(),
                uuid: Uuid::nil(),
                architecture: GuestArchitecture::X86_64,
                guest_os: GuestOs::Linux,
            },
            hardware: HardwareConfig {
                cpus: 2,
                memory_mb: 2048,
                machine: "q35".into(),
                acceleration: "kvm".into(),
            },
            storage: StorageConfig {
                disk: "/tmp/test.qcow2".into(),
                format: "qcow2".into(),
            },
            firmware: FirmwareConfig {
                kind: "bios".into(),
                secure_boot: false,
            },
        }
    }

    #[test]
    fn accepts_valid_linux_vm() {
        assert!(sample().validate_for_initial_backend().is_ok());
    }

    #[test]
    fn rejects_zero_cpu() {
        let mut c = sample();
        c.hardware.cpus = 0;
        assert_eq!(
            c.validate_for_initial_backend(),
            Err(ConfigError::InvalidResources)
        );
    }

    #[test]
    fn rejects_macos_on_generic_linux_backend() {
        let mut c = sample();
        c.vm.guest_os = GuestOs::Macos;
        assert_eq!(
            c.validate_for_initial_backend(),
            Err(ConfigError::MacosBackendUnavailable)
        );
    }
}
