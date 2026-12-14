pub mod tenancy_store;
pub use tenancy_store::{
    CapacityReservation, CgroupBinding, DiskAllocation, DiskAllocationStatus, HostCapacityLimits,
    NewVolume, OperationClaim, OperationStatus, ProvisioningOperation, RuntimeBinding,
    TenancyStore, TenancyStoreError, sha256_file,
};
pub use vm_core::ManagedImage;

use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs::{self, File, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
    sync::Mutex,
    time::{SystemTime, UNIX_EPOCH},
};
use thiserror::Error;
use uuid::Uuid;
use vm_core::VmConfig;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum VmStatus {
    Defined,
    Starting,
    Running,
    Stopping,
    Stopped,
    Failed,
}

impl VmStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Defined => "defined",
            Self::Starting => "starting",
            Self::Running => "running",
            Self::Stopping => "stopping",
            Self::Stopped => "stopped",
            Self::Failed => "failed",
        }
    }

    fn can_transition_to(self, next: Self) -> bool {
        matches!(
            (self, next),
            (Self::Defined, Self::Starting)
                | (Self::Starting, Self::Running)
                | (Self::Starting, Self::Failed)
                | (Self::Running, Self::Stopping)
                | (Self::Running, Self::Failed)
                | (Self::Stopping, Self::Stopped)
                | (Self::Stopping, Self::Failed)
                | (Self::Stopped, Self::Starting)
                | (Self::Failed, Self::Starting)
        )
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AttachedDisk {
    pub device_id: String,
    pub path: PathBuf,
    pub node_name: String,
    pub attached_at_unix: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VmRecord {
    pub config: VmConfig,
    pub status: VmStatus,
    pub qmp_socket: PathBuf,
    pub pidfile: PathBuf,
    pub created_at_unix: u64,
    pub updated_at_unix: u64,
    pub last_error: Option<String>,
    #[serde(default)]
    pub attached_disks: BTreeMap<String, AttachedDisk>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct RegistryData {
    schema_version: u32,
    vms: BTreeMap<Uuid, VmRecord>,
}

#[derive(Debug, Error)]
pub enum RegistryError {
    #[error("registry I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("registry serialization error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("VM {0} is already registered")]
    AlreadyExists(Uuid),
    #[error("VM {0} is not registered")]
    NotFound(Uuid),
    #[error("invalid VM state transition: {from} -> {to}")]
    InvalidTransition {
        from: &'static str,
        to: &'static str,
    },
    #[error("registry mutex was poisoned")]
    LockPoisoned,
    #[error("disk device {0} is already registered")]
    DeviceAlreadyExists(String),
    #[error("disk device {0} is not registered")]
    DeviceNotFound(String),
}

pub struct Registry {
    path: PathBuf,
    writer: Mutex<()>,
}

impl Registry {
    pub fn open(path: impl Into<PathBuf>) -> Result<Self, RegistryError> {
        let path = path.into();
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            fs::create_dir_all(parent)?;
        }
        if !path.exists() {
            let initial = RegistryData {
                schema_version: 1,
                vms: BTreeMap::new(),
            };
            let bytes = serde_json::to_vec_pretty(&initial)?;
            let mut file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path)?;
            file.write_all(&bytes)?;
            file.sync_all()?;
        } else {
            let _: RegistryData = Self::read_data(&path)?;
        }
        Ok(Self {
            path,
            writer: Mutex::new(()),
        })
    }

    fn read_data(path: &Path) -> Result<RegistryData, RegistryError> {
        let bytes = fs::read(path)?;
        let data: RegistryData = serde_json::from_slice(&bytes)?;
        if data.schema_version != 1 {
            return Err(serde_json::Error::io(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "unsupported registry schema version",
            ))
            .into());
        }
        Ok(data)
    }

    fn write_data(&self, data: &RegistryData) -> Result<(), RegistryError> {
        let bytes = serde_json::to_vec_pretty(data)?;
        let parent = self.path.parent().unwrap_or_else(|| Path::new("."));
        let file_name = self
            .path
            .file_name()
            .and_then(|v| v.to_str())
            .unwrap_or("registry.json");
        let temp_path = parent.join(format!(".{file_name}.{}.tmp", std::process::id()));
        let mut file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&temp_path)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        fs::rename(&temp_path, &self.path)?;
        File::open(parent)?.sync_all()?;
        Ok(())
    }

    fn load(&self) -> Result<RegistryData, RegistryError> {
        Self::read_data(&self.path)
    }

    pub fn register(
        &self,
        config: VmConfig,
        qmp_socket: PathBuf,
        pidfile: PathBuf,
    ) -> Result<VmRecord, RegistryError> {
        let _guard = self
            .writer
            .lock()
            .map_err(|_| RegistryError::LockPoisoned)?;
        let mut data = self.load()?;
        let id = config.vm.uuid;
        if data.vms.contains_key(&id) {
            return Err(RegistryError::AlreadyExists(id));
        }
        let now = now_unix();
        let record = VmRecord {
            config,
            status: VmStatus::Defined,
            qmp_socket,
            pidfile,
            created_at_unix: now,
            updated_at_unix: now,
            last_error: None,
            attached_disks: BTreeMap::new(),
        };
        data.vms.insert(id, record.clone());
        self.write_data(&data)?;
        Ok(record)
    }

    pub fn transition(
        &self,
        id: Uuid,
        next: VmStatus,
        error: Option<String>,
    ) -> Result<VmRecord, RegistryError> {
        let _guard = self
            .writer
            .lock()
            .map_err(|_| RegistryError::LockPoisoned)?;
        let mut data = self.load()?;
        let record = data.vms.get_mut(&id).ok_or(RegistryError::NotFound(id))?;
        if !record.status.can_transition_to(next) {
            return Err(RegistryError::InvalidTransition {
                from: record.status.as_str(),
                to: next.as_str(),
            });
        }
        record.status = next;
        record.updated_at_unix = now_unix();
        record.last_error = error;
        let result = record.clone();
        self.write_data(&data)?;
        Ok(result)
    }

    pub fn update_definition(
        &self,
        id: Uuid,
        config: VmConfig,
        qmp_socket: PathBuf,
        pidfile: PathBuf,
    ) -> Result<VmRecord, RegistryError> {
        let _guard = self
            .writer
            .lock()
            .map_err(|_| RegistryError::LockPoisoned)?;
        let mut data = self.load()?;
        let record = data.vms.get_mut(&id).ok_or(RegistryError::NotFound(id))?;
        if matches!(
            record.status,
            VmStatus::Starting | VmStatus::Running | VmStatus::Stopping
        ) {
            return Err(RegistryError::InvalidTransition {
                from: record.status.as_str(),
                to: "definition_update",
            });
        }
        if config.vm.uuid != id {
            return Err(RegistryError::InvalidTransition {
                from: record.status.as_str(),
                to: "different_uuid",
            });
        }
        record.config = config;
        record.qmp_socket = qmp_socket;
        record.pidfile = pidfile;
        record.updated_at_unix = now_unix();
        record.last_error = None;
        let result = record.clone();
        self.write_data(&data)?;
        Ok(result)
    }

    pub fn record_attached_disk(
        &self,
        id: Uuid,
        device_id: String,
        path: PathBuf,
        node_name: String,
    ) -> Result<VmRecord, RegistryError> {
        let _guard = self
            .writer
            .lock()
            .map_err(|_| RegistryError::LockPoisoned)?;
        let mut data = self.load()?;
        let record = data.vms.get_mut(&id).ok_or(RegistryError::NotFound(id))?;
        if record.attached_disks.contains_key(&device_id) {
            return Err(RegistryError::DeviceAlreadyExists(device_id));
        }
        record.attached_disks.insert(
            device_id.clone(),
            AttachedDisk {
                device_id,
                path,
                node_name,
                attached_at_unix: now_unix(),
            },
        );
        record.updated_at_unix = now_unix();
        let result = record.clone();
        self.write_data(&data)?;
        Ok(result)
    }

    pub fn remove_attached_disk(
        &self,
        id: Uuid,
        device_id: &str,
    ) -> Result<VmRecord, RegistryError> {
        let _guard = self
            .writer
            .lock()
            .map_err(|_| RegistryError::LockPoisoned)?;
        let mut data = self.load()?;
        let record = data.vms.get_mut(&id).ok_or(RegistryError::NotFound(id))?;
        if record.attached_disks.remove(device_id).is_none() {
            return Err(RegistryError::DeviceNotFound(device_id.to_owned()));
        }
        record.updated_at_unix = now_unix();
        let result = record.clone();
        self.write_data(&data)?;
        Ok(result)
    }

    /// Forget a runtime record. Used after an instance is deleted and its QEMU
    /// artifacts are gone; the authoritative tenancy record is unaffected.
    pub fn remove(&self, id: Uuid) -> Result<(), RegistryError> {
        let _guard = self
            .writer
            .lock()
            .map_err(|_| RegistryError::LockPoisoned)?;
        let mut data = self.load()?;
        if data.vms.remove(&id).is_none() {
            return Err(RegistryError::NotFound(id));
        }
        self.write_data(&data)?;
        Ok(())
    }

    pub fn get(&self, id: Uuid) -> Result<VmRecord, RegistryError> {
        self.load()?
            .vms
            .get(&id)
            .cloned()
            .ok_or(RegistryError::NotFound(id))
    }

    pub fn list(&self) -> Result<Vec<VmRecord>, RegistryError> {
        Ok(self.load()?.vms.into_values().collect())
    }
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

#[cfg(test)]
mod tests {
    use super::*;
    use vm_core::{
        FirmwareConfig, GuestArchitecture, GuestOs, HardwareConfig, NetworkConfig, StorageConfig,
        VmIdentity,
    };

    fn sample_config() -> VmConfig {
        VmConfig {
            vm: VmIdentity {
                name: "registry-test".into(),
                uuid: Uuid::new_v4(),
                architecture: GuestArchitecture::X86_64,
                guest_os: GuestOs::Linux,
            },
            hardware: HardwareConfig {
                cpus: 2,
                memory_mb: 1024,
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
            cloud_init: Default::default(),
        }
    }

    fn temp_registry_path() -> PathBuf {
        std::env::temp_dir().join(format!("vectolith-registry-{}.json", Uuid::new_v4()))
    }

    #[test]
    fn persists_registration_and_state_transitions() {
        let path = temp_registry_path();
        let registry = Registry::open(&path).unwrap();
        let config = sample_config();
        let id = config.vm.uuid;
        registry
            .register(config, "/tmp/vm.sock".into(), "/tmp/vm.pid".into())
            .unwrap();
        registry.transition(id, VmStatus::Starting, None).unwrap();
        registry.transition(id, VmStatus::Running, None).unwrap();

        let reopened = Registry::open(&path).unwrap();
        assert_eq!(reopened.get(id).unwrap().status, VmStatus::Running);
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn persists_attached_disk_inventory() {
        let path = temp_registry_path();
        let registry = Registry::open(&path).unwrap();
        let config = sample_config();
        let id = config.vm.uuid;
        registry
            .register(config, "/tmp/vm.sock".into(), "/tmp/vm.pid".into())
            .unwrap();
        registry
            .record_attached_disk(
                id,
                "data01".into(),
                "/var/lib/vectolith/data.qcow2".into(),
                "vectolith_data01".into(),
            )
            .unwrap();

        let reopened = Registry::open(&path).unwrap();
        let record = reopened.get(id).unwrap();
        assert_eq!(
            record.attached_disks.get("data01").unwrap().path,
            PathBuf::from("/var/lib/vectolith/data.qcow2")
        );
        reopened.remove_attached_disk(id, "data01").unwrap();
        assert!(reopened.get(id).unwrap().attached_disks.is_empty());
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn rejects_invalid_transition() {
        let path = temp_registry_path();
        let registry = Registry::open(&path).unwrap();
        let config = sample_config();
        let id = config.vm.uuid;
        registry
            .register(config, "/tmp/vm.sock".into(), "/tmp/vm.pid".into())
            .unwrap();
        assert!(matches!(
            registry.transition(id, VmStatus::Running, None),
            Err(RegistryError::InvalidTransition { .. })
        ));
        fs::remove_file(path).unwrap();
    }
}
