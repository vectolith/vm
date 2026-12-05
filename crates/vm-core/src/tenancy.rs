use serde::{Deserialize, Serialize};
use std::fmt;
use thiserror::Error;
use uuid::Uuid;

macro_rules! define_id {
    ($name:ident) => {
        #[derive(
            Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
        )]
        #[serde(transparent)]
        pub struct $name(pub Uuid);

        impl $name {
            pub fn new() -> Self {
                Self(Uuid::new_v4())
            }
        }

        impl Default for $name {
            fn default() -> Self {
                Self::new()
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                self.0.fmt(f)
            }
        }
    };
}

define_id!(ApplicationId);
define_id!(TenantId);
define_id!(InstanceId);
define_id!(WorkloadId);
define_id!(OperationId);
define_id!(VolumeId);

/// Identity of an integrating application registered with the VECTOLITH service.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Application {
    pub id: ApplicationId,
    /// Human-readable label; never used as an authorization key.
    pub name: String,
    /// Stable, caller-defined identifier for this application registration.
    pub external_key: String,
    pub enabled: bool,
}

/// A tenant is an account/user boundary inside one integrating application.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Tenant {
    pub id: TenantId,
    pub application_id: ApplicationId,
    /// Stable identifier issued by the integrating application.
    pub external_subject: String,
    pub enabled: bool,
}

/// Resource ceilings requested for a tenant instance.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ResourceProfile {
    /// Maximum number of concurrently running guest processes/tasks is enforced
    /// separately by the execution service; this is the VM vCPU ceiling.
    pub vcpus: u32,
    pub memory_mib: u64,
    pub disk_capacity_bytes: u64,
}

/// Desired instance configuration. Host paths and QEMU arguments are deliberately
/// absent: the service resolves those internally.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct InstanceSpec {
    pub profile: String,
    pub resources: ResourceProfile,
    pub guest_os: String,
    pub image_reference: String,
    /// SSH public keys injected into the guest on first boot through the
    /// cloud-init seed. Empty means the guest boots without an account key.
    #[serde(default)]
    pub ssh_authorized_keys: Vec<String>,
    /// Optional durable workspace volume this instance boots from. When set,
    /// the guest root disk is the volume rather than a disposable instance
    /// overlay, so stopping and re-provisioning the guest keeps its data,
    /// machine identity and SSH host keys.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub volume_id: Option<VolumeId>,
}

/// A service-managed, immutable guest image available to instance provisioning.
/// The backing path is internal service metadata and must never be accepted from
/// an integrating application's request body.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ManagedImage {
    pub reference: String,
    pub guest_os: String,
    pub format: String,
    pub sha256: String,
    pub backing_path: std::path::PathBuf,
    pub virtual_size_bytes: u64,
    pub enabled: bool,
}

impl ManagedImage {
    /// Validate that this catalog image can satisfy an instance request.
    /// Disk capacity is the guest-visible disk size; it must not be smaller
    /// than the backing image's virtual size.
    pub fn validate_for_instance(&self, spec: &InstanceSpec) -> Result<(), TenancyError> {
        self.validate()?;
        spec.validate()?;
        if self.reference != spec.image_reference {
            return Err(TenancyError::ImageReferenceMismatch);
        }
        if !self.guest_os.eq_ignore_ascii_case(&spec.guest_os) {
            return Err(TenancyError::ImageGuestOsMismatch);
        }
        if spec.resources.disk_capacity_bytes < self.virtual_size_bytes {
            return Err(TenancyError::ImageExceedsRequestedCapacity);
        }
        Ok(())
    }

    pub fn validate(&self) -> Result<(), TenancyError> {
        if self.reference.trim().is_empty()
            || self.reference.len() > 160
            || !self
                .reference
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b':' | b'-' | b'_' | b'.'))
        {
            return Err(TenancyError::InvalidImageReference);
        }
        if self.guest_os.trim().is_empty()
            || self.format != "qcow2"
            || self.sha256.len() != 64
            || !self.sha256.bytes().all(|b| b.is_ascii_hexdigit())
            || !self.backing_path.is_absolute()
            || self.virtual_size_bytes == 0
        {
            return Err(TenancyError::InvalidManagedImage);
        }
        Ok(())
    }
}

/// Ownership and tenancy binding for a VECTOLITH instance.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct InstanceOwnership {
    pub application_id: ApplicationId,
    pub tenant_id: TenantId,
    /// Opaque idempotency key supplied by the integrating application.
    pub provisioning_key: String,
}

/// A durable logical instance identity independent of its host or QEMU process.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Instance {
    pub id: InstanceId,
    pub ownership: InstanceOwnership,
    pub spec: InstanceSpec,
    pub state: InstanceState,
    /// Host port forwarded to the guest's SSH service, assigned once on the
    /// first provision or start and kept stable for the life of the instance.
    #[serde(default)]
    pub ssh_host_port: Option<u16>,
    pub created_at_unix: u64,
    pub updated_at_unix: u64,
}

/// Public lifecycle states for the service-level instance abstraction.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum InstanceState {
    Provisioning,
    Starting,
    Ready,
    Busy,
    Stopping,
    Stopped,
    Recovering,
    Failed,
    Deleting,
    Deleted,
}

/// Workload identity is separate from tenant ownership. An agent, model, or
/// application worker receives scoped authorization to use a tenant instance.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorkloadIdentity {
    pub id: WorkloadId,
    pub application_id: ApplicationId,
    pub tenant_id: TenantId,
    pub name: String,
    pub kind: WorkloadKind,
    pub enabled: bool,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum WorkloadKind {
    Agent,
    Model,
    ApplicationWorker,
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum TenancyError {
    #[error("application name cannot be empty")]
    EmptyApplicationName,
    #[error("invalid workspace volume record")]
    InvalidVolume,
    #[error("application external key cannot be empty")]
    EmptyApplicationKey,
    #[error("tenant external subject cannot be empty")]
    EmptyTenantSubject,
    #[error("workload name cannot be empty")]
    EmptyWorkloadName,
    #[error("resource limits must all be positive")]
    InvalidResources,
    #[error("instance profile cannot be empty")]
    EmptyProfile,
    #[error("guest OS cannot be empty")]
    EmptyGuestOs,
    #[error("image reference cannot be empty")]
    EmptyImageReference,
    #[error("managed image reference is invalid")]
    InvalidImageReference,
    #[error("managed image metadata is invalid")]
    InvalidManagedImage,
    #[error("managed image reference does not match the instance request")]
    ImageReferenceMismatch,
    #[error("managed image guest OS does not match the instance request")]
    ImageGuestOsMismatch,
    #[error("managed image virtual size exceeds requested disk capacity")]
    ImageExceedsRequestedCapacity,
    #[error("provisioning idempotency key cannot be empty")]
    EmptyProvisioningKey,
    #[error("tenant does not belong to the specified application")]
    TenantApplicationMismatch,
    #[error("workload does not belong to the specified application and tenant")]
    WorkloadScopeMismatch,
}

impl Application {
    pub fn validate(&self) -> Result<(), TenancyError> {
        if self.name.trim().is_empty() {
            return Err(TenancyError::EmptyApplicationName);
        }
        if self.external_key.trim().is_empty() {
            return Err(TenancyError::EmptyApplicationKey);
        }
        Ok(())
    }
}

impl Tenant {
    pub fn validate(&self) -> Result<(), TenancyError> {
        if self.external_subject.trim().is_empty() {
            return Err(TenancyError::EmptyTenantSubject);
        }
        Ok(())
    }
}

impl WorkloadIdentity {
    pub fn validate(&self) -> Result<(), TenancyError> {
        if self.name.trim().is_empty() {
            return Err(TenancyError::EmptyWorkloadName);
        }
        Ok(())
    }
}

impl InstanceSpec {
    pub fn validate(&self) -> Result<(), TenancyError> {
        if self.profile.trim().is_empty() {
            return Err(TenancyError::EmptyProfile);
        }
        if self.guest_os.trim().is_empty() {
            return Err(TenancyError::EmptyGuestOs);
        }
        if self.image_reference.trim().is_empty() {
            return Err(TenancyError::EmptyImageReference);
        }
        if self.resources.vcpus == 0
            || self.resources.memory_mib == 0
            || self.resources.disk_capacity_bytes == 0
        {
            return Err(TenancyError::InvalidResources);
        }
        Ok(())
    }
}

impl InstanceOwnership {
    pub fn validate(&self) -> Result<(), TenancyError> {
        if self.provisioning_key.trim().is_empty() {
            return Err(TenancyError::EmptyProvisioningKey);
        }
        Ok(())
    }

    pub fn validate_tenant(&self, tenant: &Tenant) -> Result<(), TenancyError> {
        if self.application_id != tenant.application_id || self.tenant_id != tenant.id {
            return Err(TenancyError::TenantApplicationMismatch);
        }
        Ok(())
    }
}

impl WorkloadIdentity {
    pub fn authorize_scope(
        &self,
        application_id: ApplicationId,
        tenant_id: TenantId,
    ) -> Result<(), TenancyError> {
        if !self.enabled || self.application_id != application_id || self.tenant_id != tenant_id {
            return Err(TenancyError::WorkloadScopeMismatch);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec() -> InstanceSpec {
        InstanceSpec {
            profile: "agent-execution".into(),
            resources: ResourceProfile {
                vcpus: 2,
                memory_mib: 2048,
                disk_capacity_bytes: 20 * 1024 * 1024 * 1024,
            },
            guest_os: "linux".into(),
            image_reference: "image:linux-stable".into(),
            ssh_authorized_keys: Vec::new(),
            volume_id: None,
        }
    }

    fn managed_image() -> ManagedImage {
        ManagedImage {
            reference: "image:linux-stable".into(),
            guest_os: "linux".into(),
            format: "qcow2".into(),
            sha256: "a".repeat(64),
            backing_path: std::path::PathBuf::from("/var/lib/vectolith/images/linux.qcow2"),
            virtual_size_bytes: 10 * 1024 * 1024 * 1024,
            enabled: true,
        }
    }

    #[test]
    fn managed_image_must_match_guest_and_fit_requested_capacity() {
        let image = managed_image();
        assert!(image.validate_for_instance(&spec()).is_ok());

        let mut wrong_os = spec();
        wrong_os.guest_os = "windows".into();
        assert_eq!(
            image.validate_for_instance(&wrong_os),
            Err(TenancyError::ImageGuestOsMismatch)
        );

        let mut too_small = spec();
        too_small.resources.disk_capacity_bytes = image.virtual_size_bytes - 1;
        assert_eq!(
            image.validate_for_instance(&too_small),
            Err(TenancyError::ImageExceedsRequestedCapacity)
        );

        let mut wrong_reference = spec();
        wrong_reference.image_reference = "image:other".into();
        assert_eq!(
            image.validate_for_instance(&wrong_reference),
            Err(TenancyError::ImageReferenceMismatch)
        );
    }

    #[test]
    fn validates_application_and_tenant_identity() {
        let app_id = ApplicationId::new();
        let tenant = Tenant {
            id: TenantId::new(),
            application_id: app_id,
            external_subject: "account-123".into(),
            enabled: true,
        };
        assert!(tenant.validate().is_ok());
        let owner = InstanceOwnership {
            application_id: app_id,
            tenant_id: tenant.id,
            provisioning_key: "request-1".into(),
        };
        assert!(owner.validate_tenant(&tenant).is_ok());
    }

    #[test]
    fn rejects_cross_application_tenant_binding() {
        let tenant = Tenant {
            id: TenantId::new(),
            application_id: ApplicationId::new(),
            external_subject: "account-123".into(),
            enabled: true,
        };
        let owner = InstanceOwnership {
            application_id: ApplicationId::new(),
            tenant_id: tenant.id,
            provisioning_key: "request-1".into(),
        };
        assert_eq!(
            owner.validate_tenant(&tenant),
            Err(TenancyError::TenantApplicationMismatch)
        );
    }

    #[test]
    fn validates_instance_resource_profile() {
        assert!(spec().validate().is_ok());
        let mut invalid = spec();
        invalid.resources.disk_capacity_bytes = 0;
        assert_eq!(invalid.validate(), Err(TenancyError::InvalidResources));
    }

    #[test]
    fn workload_cannot_cross_tenant_scope_or_use_disabled_identity() {
        let app = ApplicationId::new();
        let tenant = TenantId::new();
        let workload = WorkloadIdentity {
            id: WorkloadId::new(),
            application_id: app,
            tenant_id: tenant,
            name: "agent".into(),
            kind: WorkloadKind::Agent,
            enabled: true,
        };
        assert!(workload.authorize_scope(app, tenant).is_ok());
        assert_eq!(
            workload.authorize_scope(app, TenantId::new()),
            Err(TenancyError::WorkloadScopeMismatch)
        );
    }

    #[test]
    fn provisioning_key_must_be_present() {
        let owner = InstanceOwnership {
            application_id: ApplicationId::new(),
            tenant_id: TenantId::new(),
            provisioning_key: " ".into(),
        };
        assert_eq!(owner.validate(), Err(TenancyError::EmptyProvisioningKey));
    }
}

/// Lifecycle of a durable workspace volume.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum VolumeState {
    /// Recorded, disk not yet created.
    Reserved,
    /// Disk image is being created or adopted.
    Creating,
    /// Disk exists and no guest is attached.
    Ready,
    /// A guest instance holds the volume.
    Attached,
    /// Creation failed; requires operator review.
    Failed,
}

impl VolumeState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Reserved => "reserved",
            Self::Creating => "creating",
            Self::Ready => "ready",
            Self::Attached => "attached",
            Self::Failed => "failed",
        }
    }
}

/// A durable workspace volume: a qcow2 disk that outlives the instances
/// attached to it. One instance may hold it at a time; detaching keeps the
/// data so a replacement guest re-attaches the same disk.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct VolumeRecord {
    pub id: VolumeId,
    pub application_id: ApplicationId,
    pub tenant_id: TenantId,
    /// Idempotency key supplied by the integrating application.
    pub idempotency_key: String,
    pub image_reference: String,
    pub capacity_bytes: u64,
    /// Service-private disk path. Never accepted from a request body.
    pub disk_path: std::path::PathBuf,
    pub state: VolumeState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attached_instance: Option<InstanceId>,
    /// Host port forwarded to the guest SSH service. Reserved once so a
    /// replacement guest is reachable at the same address.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ssh_host_port: Option<u16>,
    pub created_at_unix: u64,
    pub updated_at_unix: u64,
}

impl VolumeRecord {
    pub fn validate(&self) -> Result<(), TenancyError> {
        if self.capacity_bytes == 0
            || !self.disk_path.is_absolute()
            || self.idempotency_key.trim().is_empty()
            || self.idempotency_key.len() > 200
        {
            return Err(TenancyError::InvalidVolume);
        }
        match (self.state, self.attached_instance) {
            (VolumeState::Attached, Some(_)) => Ok(()),
            (VolumeState::Attached, None) => Err(TenancyError::InvalidVolume),
            (VolumeState::Ready | VolumeState::Reserved | VolumeState::Creating, Some(_)) => {
                Err(TenancyError::InvalidVolume)
            }
            _ => Ok(()),
        }
    }
}
