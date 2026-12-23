pub mod tenancy;
pub use tenancy::{
    Application, ApplicationId, Instance, InstanceId, InstanceOwnership, InstanceSpec,
    InstanceState, ManagedImage, OperationId, ResourceProfile, TenancyError, Tenant, TenantId,
    VolumeId, VolumeRecord, VolumeState, WorkloadId, WorkloadIdentity, WorkloadKind,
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
    #[serde(default)]
    pub network: NetworkConfig,
    #[serde(default)]
    pub cloud_init: CloudInitConfig,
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

/// Optional NoCloud seed so first boot creates the configured account;
/// SSH access is enabled when authorized public keys are supplied.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct CloudInitConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub hostname: Option<String>,
    #[serde(default)]
    pub user: Option<String>,
    #[serde(default)]
    pub ssh_authorized_keys: Vec<String>,
    /// Stable cloud-init instance identity. Set for volume-backed guests so a
    /// re-provisioned guest is recognised as the same machine and does not
    /// reset first-boot state.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instance_id: Option<String>,
    /// Optional complete cloud-config user-data file, read when the seed is built.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_data_file: Option<PathBuf>,
}

impl CloudInitConfig {
    pub fn user_or_default(&self) -> String {
        self.user
            .clone()
            .filter(|user| !user.trim().is_empty())
            .unwrap_or_else(|| "runner".into())
    }
}

/// Guest networking. "user" (QEMU SLIRP) provides outbound NAT and optional
/// loopback SSH forwarding; "tap" attaches to a pre-created host TAP device;
/// "none" disables guest networking.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NetworkConfig {
    #[serde(default = "default_network_mode")]
    pub mode: String,
    #[serde(default)]
    pub ssh_host_port: Option<u16>,
    /// Existing host TAP interface, used only when mode is "tap".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tap_interface: Option<String>,
}

fn default_network_mode() -> String {
    "user".into()
}

impl Default for NetworkConfig {
    fn default() -> Self {
        Self {
            mode: default_network_mode(),
            ssh_host_port: None,
            tap_interface: None,
        }
    }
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
    "uefi".into()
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
    #[error("KVM is required; TCG software emulation is disabled")]
    UnsupportedAcceleration,
    #[error("unsupported machine type")]
    UnsupportedMachine,
    #[error("the initial KVM backend supports UEFI without secure boot only")]
    UnsupportedFirmware,
    #[error("only qcow2 disks are supported")]
    UnsupportedDiskFormat,
    #[error("disk path must be absolute")]
    DiskPathNotAbsolute,
    #[error("macOS guests require a compliant Apple-hardware backend")]
    MacosBackendUnavailable,
    #[error("unsupported network mode")]
    UnsupportedNetworkMode,
    #[error("SSH forwarding requires network mode \"user\"")]
    SshForwardNeedsUserNetwork,
    #[error("tap network mode requires an existing host TAP interface name")]
    TapInterfaceRequired,
    #[error("TAP interface name must be 1-15 ASCII letters, digits, '_', '-' or '.'")]
    InvalidTapInterface,
    #[error("tap_interface can only be set when network mode is \"tap\"")]
    UnexpectedTapInterface,
}

impl VmConfig {
    pub fn validate_for_initial_backend(&self) -> Result<(), ConfigError> {
        if self.vm.name.trim().is_empty() {
            return Err(ConfigError::EmptyName);
        }
        if self.hardware.cpus == 0 || self.hardware.memory_mb == 0 {
            return Err(ConfigError::InvalidResources);
        }
        let expected_machine = match self.vm.architecture {
            GuestArchitecture::X86_64 => "q35",
            GuestArchitecture::Aarch64 => "virt",
        };
        if self.hardware.acceleration != "kvm" {
            return Err(ConfigError::UnsupportedAcceleration);
        }
        if self.hardware.machine != expected_machine {
            return Err(ConfigError::UnsupportedMachine);
        }
        if self.firmware.kind != "uefi" || self.firmware.secure_boot {
            return Err(ConfigError::UnsupportedFirmware);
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
        if !matches!(self.network.mode.as_str(), "user" | "none" | "tap") {
            return Err(ConfigError::UnsupportedNetworkMode);
        }
        if self.network.ssh_host_port.is_some() && self.network.mode != "user" {
            return Err(ConfigError::SshForwardNeedsUserNetwork);
        }
        match (
            self.network.mode.as_str(),
            self.network.tap_interface.as_deref(),
        ) {
            ("tap", Some(name))
                if !name.is_empty()
                    && name.len() <= 15
                    && name.bytes().all(|byte| {
                        byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.')
                    }) => {}
            ("tap", Some(_)) => return Err(ConfigError::InvalidTapInterface),
            ("tap", None) => return Err(ConfigError::TapInterfaceRequired),
            (_, Some(_)) => return Err(ConfigError::UnexpectedTapInterface),
            _ => {}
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
                kind: "uefi".into(),
                secure_boot: false,
            },
            network: NetworkConfig {
                mode: "user".into(),
                ssh_host_port: None,
                tap_interface: None,
            },
            cloud_init: CloudInitConfig::default(),
        }
    }

    #[test]
    fn accepts_user_network_with_ssh_forward() {
        let mut config = sample();
        config.network.ssh_host_port = Some(2222);
        assert!(config.validate_for_initial_backend().is_ok());
    }

    #[test]
    fn rejects_unknown_network_mode() {
        let mut config = sample();
        config.network.mode = "bridge".into();
        assert_eq!(
            config.validate_for_initial_backend(),
            Err(ConfigError::UnsupportedNetworkMode)
        );
    }

    #[test]
    fn rejects_ssh_forward_without_user_network() {
        let mut config = sample();
        config.network.mode = "none".into();
        config.network.ssh_host_port = Some(2222);
        assert_eq!(
            config.validate_for_initial_backend(),
            Err(ConfigError::SshForwardNeedsUserNetwork)
        );
    }

    #[test]
    fn rejects_tcg_acceleration() {
        let mut config = sample();
        config.hardware.acceleration = "tcg".into();
        assert_eq!(
            config.validate_for_initial_backend(),
            Err(ConfigError::UnsupportedAcceleration)
        );
    }

    #[test]
    fn accepts_aarch64_with_virt_machine() {
        let mut config = sample();
        config.vm.architecture = GuestArchitecture::Aarch64;
        config.hardware.machine = "virt".into();
        assert!(config.validate_for_initial_backend().is_ok());
    }

    #[test]
    fn accepts_tap_network_with_a_precreated_interface() {
        let mut config = sample();
        config.network.mode = "tap".into();
        config.network.tap_interface = Some("vmtap0".into());
        assert!(config.validate_for_initial_backend().is_ok());
    }

    #[test]
    fn rejects_tap_network_without_an_interface() {
        let mut config = sample();
        config.network.mode = "tap".into();
        assert_eq!(
            config.validate_for_initial_backend(),
            Err(ConfigError::TapInterfaceRequired)
        );
    }

    #[test]
    fn rejects_secure_boot_until_firmware_variables_are_provisioned_for_it() {
        let mut config = sample();
        config.firmware.secure_boot = true;
        assert_eq!(
            config.validate_for_initial_backend(),
            Err(ConfigError::UnsupportedFirmware)
        );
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
