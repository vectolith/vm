use rusqlite::{Connection, OptionalExtension, params};
use sha2::{Digest, Sha256};
use std::{
    fs::File,
    io::Read,
    path::Path,
    sync::Mutex,
    time::{SystemTime, UNIX_EPOCH},
};
use thiserror::Error;
use vm_core::{
    Application, ApplicationId, Instance, InstanceId, InstanceOwnership, InstanceSpec,
    InstanceState, ManagedImage, OperationId, Tenant, TenantId, VolumeId, VolumeRecord,
    VolumeState, WorkloadId, WorkloadIdentity,
};

const SCHEMA_VERSION: i64 = 13;

#[derive(Debug, Error)]
pub enum TenancyStoreError {
    #[error("image file I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("database error: {0}")]
    Database(#[from] rusqlite::Error),
    #[error("serialization error: {0}")]
    Serialization(#[from] serde_json::Error),
    #[error("application, tenant, instance, or workload was not found")]
    NotFound,
    #[error("an idempotency key was reused with a different request")]
    IdempotencyConflict,
    #[error("application or tenant is disabled")]
    Disabled,
    #[error("tenant does not belong to the specified application")]
    TenantScopeMismatch,
    #[error("invalid tenancy record: {0}")]
    Validation(String),
    #[error("database schema version {0} is not supported")]
    UnsupportedSchema(i64),
    #[error("database mutex was poisoned")]
    LockPoisoned,
    #[error("invalid instance state transition")]
    InvalidInstanceTransition,
    #[error("runtime VM is already bound to another instance")]
    RuntimeAlreadyBound,
    #[error("instance already has a different runtime VM binding")]
    RuntimeBindingConflict,
    #[error("instance already has a different cgroup binding")]
    CgroupBindingConflict,
    #[error("application credential is invalid or revoked")]
    InvalidCredential,
    #[error("application is disabled")]
    ApplicationDisabled,
    #[error("operation lease owner and duration must be valid")]
    InvalidOperationLease,
    #[error("operation claim is no longer owned by this worker")]
    OperationClaimLost,
    #[error("managed image reference is not available")]
    ImageNotFound,
    #[error("managed image backing file failed digest verification")]
    ImageDigestMismatch,
    #[error("disk allocation already exists for this instance")]
    DiskAllocationExists,
    #[error("workspace volume is attached to a live instance")]
    VolumeInUse,
    #[error("invalid workspace volume state transition")]
    InvalidVolumeTransition,
    #[error("invalid disk allocation state transition")]
    InvalidDiskAllocationTransition,
    #[error("requested resources exceed remaining host capacity")]
    CapacityExceeded,
    #[error("instance already has a different capacity reservation")]
    CapacityReservationConflict,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum OperationStatus {
    Accepted,
    Running,
    Succeeded,
    Failed,
    Cancelled,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
pub struct ProvisioningOperation {
    pub id: OperationId,
    pub application_id: ApplicationId,
    pub tenant_id: TenantId,
    pub instance_id: InstanceId,
    pub kind: String,
    pub status: OperationStatus,
    pub created_at_unix: u64,
    pub updated_at_unix: u64,
    pub error: Option<String>,
}

/// A worker's time-bounded claim on a durable provisioning operation.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
pub struct OperationClaim {
    pub operation: ProvisioningOperation,
    pub lease_owner: String,
    pub lease_expires_at_unix: u64,
    pub attempt: u64,
}

/// Durable mapping from a tenant-owned logical instance to its host runtime VM.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
pub struct RuntimeBinding {
    pub application_id: ApplicationId,
    pub tenant_id: TenantId,
    pub instance_id: InstanceId,
    /// Opaque runtime identifier; callers must not infer host paths or QEMU details.
    pub runtime_vm_id: String,
    pub created_at_unix: u64,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum DiskAllocationStatus {
    Reserved,
    Creating,
    Allocated,
    Failed,
}

/// Host capacity ceilings used for aggregate instance admission.
#[derive(Debug, Clone, Copy, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
pub struct HostCapacityLimits {
    pub vcpus: u32,
    pub memory_mib: u64,
    pub disk_bytes: u64,
}

/// Durable per-instance reservation against aggregate host capacity.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
pub struct CapacityReservation {
    pub instance_id: InstanceId,
    pub vcpus: u32,
    pub memory_mib: u64,
    pub disk_bytes: u64,
    pub compute_active: bool,
    pub disk_active: bool,
}

/// Durable identity and enforced limits for an instance's delegated cgroup v2 group.
/// The relative path is always the canonical instance UUID; root_path is the
/// canonical service-owned delegated subtree selected by the host operator.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
pub struct CgroupBinding {
    pub instance_id: InstanceId,
    pub root_path: std::path::PathBuf,
    pub relative_path: String,
    pub memory_max_bytes: u64,
    pub cpu_quota_micros: u64,
    pub cpu_period_micros: u64,
    pub pids_max: u64,
    pub created_at_unix: u64,
}

/// Durable journal entry for one instance's writable guest disk.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
pub struct DiskAllocation {
    pub instance_id: InstanceId,
    pub image_reference: String,
    pub backing_path: std::path::PathBuf,
    pub overlay_path: std::path::PathBuf,
    pub capacity_bytes: u64,
    pub status: DiskAllocationStatus,
    pub created_at_unix: u64,
    pub updated_at_unix: u64,
}

/// Transactional SQLite persistence for service-level tenancy records.
///
/// Each method opens a transaction for its complete write. SQLite uniqueness
/// constraints enforce application keys, tenant subjects, and per-tenant
/// provisioning idempotency across processes sharing the database file.
pub struct TenancyStore {
    connection: Mutex<Connection>,
}

impl TenancyStore {
    pub fn open(path: impl AsRef<Path>) -> Result<Self, TenancyStoreError> {
        let connection = Connection::open(path)?;
        connection.busy_timeout(std::time::Duration::from_secs(5))?;
        connection.execute_batch(
            "PRAGMA foreign_keys = ON;
             PRAGMA journal_mode = WAL;
             PRAGMA synchronous = FULL;",
        )?;
        migrate(&connection)?;
        Ok(Self {
            connection: Mutex::new(connection),
        })
    }

    pub fn open_in_memory() -> Result<Self, TenancyStoreError> {
        let connection = Connection::open_in_memory()?;
        connection.execute_batch("PRAGMA foreign_keys = ON;")?;
        migrate(&connection)?;
        Ok(Self {
            connection: Mutex::new(connection),
        })
    }

    /// Persist only the digest of a high-entropy application API key.
    pub fn register_api_key(
        &self,
        application_id: ApplicationId,
        api_key: &str,
    ) -> Result<(), TenancyStoreError> {
        if api_key.len() < 32 || api_key.len() > 256 {
            return Err(TenancyStoreError::Validation(
                "API keys must contain 32-256 characters".into(),
            ));
        }
        let digest = credential_digest(api_key);
        let mut conn = self
            .connection
            .lock()
            .map_err(|_| TenancyStoreError::LockPoisoned)?;
        let tx = conn.transaction()?;
        let enabled: Option<i64> = tx
            .query_row(
                "SELECT enabled FROM applications WHERE id = ?1",
                [application_id.to_string()],
                |row| row.get(0),
            )
            .optional()?;
        match enabled {
            None => return Err(TenancyStoreError::NotFound),
            Some(0) => return Err(TenancyStoreError::Disabled),
            Some(_) => {}
        }
        tx.execute("INSERT INTO application_credentials (key_digest, application_id, created_at_unix) VALUES (?1, ?2, ?3)", params![digest, application_id.to_string(), to_sql_u64(now_unix())])?;
        tx.commit()?;
        Ok(())
    }

    /// Authenticate an application using its high-entropy API key.
    pub fn authenticate_application(
        &self,
        api_key: &str,
    ) -> Result<ApplicationId, TenancyStoreError> {
        if api_key.len() < 32 || api_key.len() > 256 {
            return Err(TenancyStoreError::InvalidCredential);
        }
        let digest = credential_digest(api_key);
        let conn = self
            .connection
            .lock()
            .map_err(|_| TenancyStoreError::LockPoisoned)?;
        let result: Option<(String, i64)> = conn.query_row(
            "SELECT c.application_id, a.enabled FROM application_credentials c INNER JOIN applications a ON a.id = c.application_id WHERE c.key_digest = ?1",
            [digest], |row| Ok((row.get(0)?, row.get(1)?)),
        ).optional()?;
        let (application_id, enabled) = result.ok_or(TenancyStoreError::InvalidCredential)?;
        if enabled == 0 {
            return Err(TenancyStoreError::ApplicationDisabled);
        }
        let id = uuid::Uuid::parse_str(&application_id)
            .map_err(|error| TenancyStoreError::Validation(error.to_string()))?;
        Ok(ApplicationId(id))
    }
    /// Revoke an application API key. The raw key is never persisted.
    pub fn revoke_api_key(
        &self,
        application_id: ApplicationId,
        api_key: &str,
    ) -> Result<bool, TenancyStoreError> {
        if api_key.len() < 32 || api_key.len() > 256 {
            return Err(TenancyStoreError::InvalidCredential);
        }
        let digest = credential_digest(api_key);
        let conn = self
            .connection
            .lock()
            .map_err(|_| TenancyStoreError::LockPoisoned)?;
        let changed = conn.execute(
            "DELETE FROM application_credentials WHERE key_digest = ?1 AND application_id = ?2",
            params![digest, application_id.to_string()],
        )?;
        Ok(changed == 1)
    }

    /// Resolve an external account subject only inside the authenticated application.
    pub fn get_tenant_by_external_subject(
        &self,
        application_id: ApplicationId,
        external_subject: &str,
    ) -> Result<Tenant, TenancyStoreError> {
        let conn = self
            .connection
            .lock()
            .map_err(|_| TenancyStoreError::LockPoisoned)?;
        let app_enabled: Option<i64> = conn
            .query_row(
                "SELECT enabled FROM applications WHERE id = ?1",
                [application_id.to_string()],
                |row| row.get(0),
            )
            .optional()?;
        match app_enabled {
            None => return Err(TenancyStoreError::NotFound),
            Some(0) => return Err(TenancyStoreError::ApplicationDisabled),
            Some(_) => {}
        }
        let document: Option<String> = conn
            .query_row(
                "SELECT document FROM tenants WHERE application_id = ?1 AND external_subject = ?2",
                params![application_id.to_string(), external_subject],
                |row| row.get(0),
            )
            .optional()?;
        let tenant: Tenant = serde_json::from_str(&document.ok_or(TenancyStoreError::NotFound)?)?;
        if !tenant.enabled {
            return Err(TenancyStoreError::Disabled);
        }
        Ok(tenant)
    }

    /// Resolve a tenant by external subject across every application. The admin
    /// CLI uses this when the operator knows the subject but not the owning
    /// application; an ambiguous subject is rejected rather than guessed.
    pub fn get_tenant_by_external_subject_any(
        &self,
        external_subject: &str,
    ) -> Result<Tenant, TenancyStoreError> {
        if external_subject.trim().is_empty() {
            return Err(TenancyStoreError::Validation(
                "tenant subject cannot be empty".into(),
            ));
        }
        let conn = self
            .connection
            .lock()
            .map_err(|_| TenancyStoreError::LockPoisoned)?;
        let mut statement =
            conn.prepare("SELECT document FROM tenants WHERE external_subject = ?1")?;
        let rows = statement.query_map([external_subject], |row| row.get::<_, String>(0))?;
        let mut tenants = Vec::new();
        for row in rows {
            tenants.push(serde_json::from_str::<Tenant>(&row?)?);
        }
        match tenants.len() {
            0 => Err(TenancyStoreError::NotFound),
            1 => Ok(tenants.remove(0)),
            _ => Err(TenancyStoreError::Validation(
                "external subject is ambiguous across applications".into(),
            )),
        }
    }

    pub fn register_application(&self, app: Application) -> Result<Application, TenancyStoreError> {
        app.validate()
            .map_err(|error| TenancyStoreError::Validation(error.to_string()))?;
        let mut conn = self
            .connection
            .lock()
            .map_err(|_| TenancyStoreError::LockPoisoned)?;
        let tx = conn.transaction()?;
        tx.execute(
            "INSERT INTO applications (id, external_key, enabled, document) VALUES (?1, ?2, ?3, ?4)",
            params![app.id.to_string(), app.external_key, app.enabled, serde_json::to_string(&app)?],
        )?;
        tx.commit()?;
        Ok(app)
    }

    pub fn register_tenant(&self, tenant: Tenant) -> Result<Tenant, TenancyStoreError> {
        tenant
            .validate()
            .map_err(|error| TenancyStoreError::Validation(error.to_string()))?;
        let mut conn = self
            .connection
            .lock()
            .map_err(|_| TenancyStoreError::LockPoisoned)?;
        let tx = conn.transaction()?;
        let enabled: Option<i64> = tx
            .query_row(
                "SELECT enabled FROM applications WHERE id = ?1",
                [tenant.application_id.to_string()],
                |row| row.get(0),
            )
            .optional()?;
        match enabled {
            None => return Err(TenancyStoreError::NotFound),
            Some(0) => return Err(TenancyStoreError::Disabled),
            Some(_) => {}
        }
        tx.execute(
            "INSERT INTO tenants (id, application_id, external_subject, document)
             VALUES (?1, ?2, ?3, ?4)",
            params![
                tenant.id.to_string(),
                tenant.application_id.to_string(),
                tenant.external_subject,
                serde_json::to_string(&tenant)?
            ],
        )?;
        tx.commit()?;
        Ok(tenant)
    }

    /// Creates an instance or returns the original record for an identical
    /// provisioning request. A reused key with a different tenant/spec is rejected.
    pub fn create_instance(
        &self,
        application_id: ApplicationId,
        tenant_id: TenantId,
        provisioning_key: &str,
        spec: InstanceSpec,
    ) -> Result<Instance, TenancyStoreError> {
        spec.validate()
            .map_err(|error| TenancyStoreError::Validation(error.to_string()))?;
        if provisioning_key.trim().is_empty() {
            return Err(TenancyStoreError::IdempotencyConflict);
        }
        let mut conn = self
            .connection
            .lock()
            .map_err(|_| TenancyStoreError::LockPoisoned)?;
        let tx = conn.transaction()?;
        let tenant_doc: Option<String> = tx
            .query_row(
                "SELECT document FROM tenants WHERE id = ?1 AND application_id = ?2",
                params![tenant_id.to_string(), application_id.to_string()],
                |row| row.get(0),
            )
            .optional()?;
        let tenant: Tenant =
            serde_json::from_str(&tenant_doc.ok_or(TenancyStoreError::TenantScopeMismatch)?)?;
        if !tenant.enabled {
            return Err(TenancyStoreError::Disabled);
        }
        let app_enabled: i64 = tx
            .query_row(
                "SELECT enabled FROM applications WHERE id = ?1",
                [application_id.to_string()],
                |row| row.get(0),
            )
            .optional()?
            .ok_or(TenancyStoreError::NotFound)?;
        if app_enabled == 0 {
            return Err(TenancyStoreError::Disabled);
        }

        let existing: Option<String> = tx
            .query_row(
                "SELECT document FROM instances
             WHERE application_id = ?1 AND tenant_id = ?2 AND provisioning_key = ?3",
                params![
                    application_id.to_string(),
                    tenant_id.to_string(),
                    provisioning_key
                ],
                |row| row.get(0),
            )
            .optional()?;
        if let Some(document) = existing {
            let instance: Instance = serde_json::from_str(&document)?;
            if instance.spec != spec {
                return Err(TenancyStoreError::IdempotencyConflict);
            }
            tx.commit()?;
            return Ok(instance);
        }

        let now = now_unix();
        let instance = Instance {
            id: InstanceId::new(),
            ownership: InstanceOwnership {
                application_id,
                tenant_id,
                provisioning_key: provisioning_key.to_owned(),
            },
            spec,
            state: InstanceState::Provisioning,
            ssh_host_port: None,
            created_at_unix: now,
            updated_at_unix: now,
        };
        tx.execute(
            "INSERT INTO instances
             (id, application_id, tenant_id, provisioning_key, document)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                instance.id.to_string(),
                application_id.to_string(),
                tenant_id.to_string(),
                provisioning_key,
                serde_json::to_string(&instance)?
            ],
        )?;

        let operation = ProvisioningOperation {
            id: OperationId::new(),
            application_id,
            tenant_id,
            instance_id: instance.id,
            kind: "provision_instance".into(),
            status: OperationStatus::Accepted,
            created_at_unix: now,
            updated_at_unix: now,
            error: None,
        };
        tx.execute(
                "INSERT INTO operations
                 (id, application_id, tenant_id, instance_id, status, document, created_at_unix, kind)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                params![operation.id.to_string(), application_id.to_string(),
                    tenant_id.to_string(), instance.id.to_string(),
                    "accepted", serde_json::to_string(&operation)?,
                    to_sql_u64(now), operation.kind.clone()],
        )?;
        tx.commit()?;
        Ok(instance)
    }

    /// Register an immutable service-managed image. The reference is unique and
    /// cannot be overwritten; the backing file is canonicalized and SHA-256
    /// verified before its metadata is committed.
    /// Reserve the service-selected overlay path before any filesystem mutation.
    /// Callers must derive paths beneath a private service-owned directory; this
    /// method rejects relative paths and persists one immutable allocation per instance.
    pub fn reserve_disk_allocation(
        &self,
        operation_id: OperationId,
        worker_id: &str,
        instance_id: InstanceId,
        image_reference: &str,
        overlay_path: std::path::PathBuf,
        capacity_bytes: u64,
    ) -> Result<DiskAllocation, TenancyStoreError> {
        if worker_id.trim().is_empty() || worker_id.len() > 128 {
            return Err(TenancyStoreError::InvalidOperationLease);
        }
        if !overlay_path.is_absolute() || capacity_bytes == 0 {
            return Err(TenancyStoreError::Validation(
                "invalid disk allocation path or capacity".into(),
            ));
        }
        let image = self.resolve_managed_image(image_reference)?;
        if capacity_bytes < image.virtual_size_bytes {
            return Err(TenancyStoreError::Validation(
                "disk capacity is smaller than the managed image".into(),
            ));
        }
        let now = now_unix();
        let allocation = DiskAllocation {
            instance_id,
            image_reference: image.reference.clone(),
            backing_path: image.backing_path.clone(),
            overlay_path,
            capacity_bytes,
            status: DiskAllocationStatus::Reserved,
            created_at_unix: now,
            updated_at_unix: now,
        };
        let mut conn = self
            .connection
            .lock()
            .map_err(|_| TenancyStoreError::LockPoisoned)?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let now = now_unix();
        let operation_document: Option<String> = tx
            .query_row(
                "SELECT document FROM operations WHERE id = ?1 AND instance_id = ?2
             AND kind = 'provision_instance' AND status = 'running'
             AND lease_owner = ?3 AND lease_expires_at_unix > ?4",
                params![
                    operation_id.to_string(),
                    instance_id.to_string(),
                    worker_id,
                    to_sql_u64(now)
                ],
                |row| row.get(0),
            )
            .optional()?;
        if operation_document.is_none() {
            return Err(TenancyStoreError::OperationClaimLost);
        }
        let instance_document: Option<String> = tx
            .query_row(
                "SELECT document FROM instances WHERE id = ?1",
                [instance_id.to_string()],
                |row| row.get(0),
            )
            .optional()?;
        let instance: Instance =
            serde_json::from_str(&instance_document.ok_or(TenancyStoreError::NotFound)?)?;
        image
            .validate_for_instance(&instance.spec)
            .map_err(|error| TenancyStoreError::Validation(error.to_string()))?;
        if capacity_bytes != instance.spec.resources.disk_capacity_bytes {
            return Err(TenancyStoreError::Validation(
                "allocation capacity must equal the instance disk capacity".into(),
            ));
        }
        tx.execute(
            "INSERT INTO disk_allocations (instance_id, status, document, created_at_unix)
             VALUES (?1, 'reserved', ?2, ?3)",
            params![instance_id.to_string(), serde_json::to_string(&allocation)?,
                to_sql_u64(now_unix())],
        ).map_err(|error| {
            if matches!(error, rusqlite::Error::SqliteFailure(ref e, _) if e.code == rusqlite::ErrorCode::ConstraintViolation) {
                TenancyStoreError::DiskAllocationExists
            } else { TenancyStoreError::Database(error) }
        })?;
        tx.commit()?;
        Ok(allocation)
    }

    /// Atomically reserve aggregate CPU, memory, and virtual disk capacity.
    /// Repeated calls for the same instance are idempotent only for identical
    /// resource requests; reservations are shared across daemon processes.
    pub fn reserve_instance_capacity(
        &self,
        instance_id: InstanceId,
        vcpus: u32,
        memory_mib: u64,
        disk_bytes: u64,
        limits: HostCapacityLimits,
    ) -> Result<CapacityReservation, TenancyStoreError> {
        if vcpus == 0
            || memory_mib == 0
            || disk_bytes == 0
            || limits.vcpus == 0
            || limits.memory_mib == 0
            || limits.disk_bytes == 0
            || memory_mib > i64::MAX as u64
            || disk_bytes > i64::MAX as u64
        {
            return Err(TenancyStoreError::Validation(
                "invalid host capacity reservation".into(),
            ));
        }
        let mut conn = self
            .connection
            .lock()
            .map_err(|_| TenancyStoreError::LockPoisoned)?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let instance_exists: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM instances WHERE id = ?1)",
            [instance_id.to_string()],
            |row| row.get(0),
        )?;
        if !instance_exists {
            return Err(TenancyStoreError::NotFound);
        }

        let existing: Option<(u32, u64, u64, bool, bool)> = tx
            .query_row(
                "SELECT vcpus, memory_mib, disk_bytes, compute_active, disk_active
             FROM instance_capacity_reservations WHERE instance_id = ?1",
                [instance_id.to_string()],
                |row| {
                    Ok((
                        row.get(0)?,
                        from_sql_u64(row.get::<_, i64>(1)?),
                        from_sql_u64(row.get::<_, i64>(2)?),
                        row.get(3)?,
                        row.get(4)?,
                    ))
                },
            )
            .optional()?;
        if let Some((old_vcpus, old_memory, old_disk, compute_active, disk_active)) = existing {
            if old_vcpus != vcpus || old_memory != memory_mib || old_disk != disk_bytes {
                return Err(TenancyStoreError::CapacityReservationConflict);
            }
            if !compute_active || !disk_active {
                let (used_vcpus, used_memory, used_disk): (i64, i64, i64) = tx.query_row(
                    "SELECT COALESCE(SUM(CASE WHEN compute_active = 1 THEN vcpus ELSE 0 END), 0),
                            COALESCE(SUM(CASE WHEN compute_active = 1 THEN memory_mib ELSE 0 END), 0),
                            COALESCE(SUM(CASE WHEN disk_active = 1 THEN disk_bytes ELSE 0 END), 0)
                     FROM instance_capacity_reservations",
                    [], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )?;
                if (!compute_active
                    && (used_vcpus as u64 + vcpus as u64 > limits.vcpus as u64
                        || used_memory as u64 + memory_mib > limits.memory_mib))
                    || (!disk_active && used_disk as u64 + disk_bytes > limits.disk_bytes)
                {
                    return Err(TenancyStoreError::CapacityExceeded);
                }
                tx.execute(
                    "UPDATE instance_capacity_reservations SET compute_active = 1, disk_active = 1
                     WHERE instance_id = ?1",
                    [instance_id.to_string()],
                )?;
            }
            tx.commit()?;
            return Ok(CapacityReservation {
                instance_id,
                vcpus,
                memory_mib,
                disk_bytes,
                compute_active: true,
                disk_active: true,
            });
        }

        let (used_vcpus, used_memory, used_disk): (i64, i64, i64) = tx.query_row(
            "SELECT COALESCE(SUM(CASE WHEN compute_active = 1 THEN vcpus ELSE 0 END), 0),
                    COALESCE(SUM(CASE WHEN compute_active = 1 THEN memory_mib ELSE 0 END), 0),
                    COALESCE(SUM(CASE WHEN disk_active = 1 THEN disk_bytes ELSE 0 END), 0)
             FROM instance_capacity_reservations",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )?;
        if used_vcpus as u64 + vcpus as u64 > limits.vcpus as u64
            || used_memory as u64 + memory_mib > limits.memory_mib
            || used_disk as u64 + disk_bytes > limits.disk_bytes
        {
            return Err(TenancyStoreError::CapacityExceeded);
        }
        tx.execute(
            "INSERT INTO instance_capacity_reservations
             (instance_id, vcpus, memory_mib, disk_bytes, compute_active, disk_active)
             VALUES (?1, ?2, ?3, ?4, 1, 1)",
            params![
                instance_id.to_string(),
                vcpus,
                to_sql_u64(memory_mib),
                to_sql_u64(disk_bytes)
            ],
        )?;
        tx.commit()?;
        Ok(CapacityReservation {
            instance_id,
            vcpus,
            memory_mib,
            disk_bytes,
            compute_active: true,
            disk_active: true,
        })
    }

    /// Release CPU and memory after a VM has been verified stopped. Disk
    /// reservation remains until the corresponding overlay is safely deleted.
    pub fn release_compute_capacity(
        &self,
        instance_id: InstanceId,
    ) -> Result<bool, TenancyStoreError> {
        let conn = self
            .connection
            .lock()
            .map_err(|_| TenancyStoreError::LockPoisoned)?;
        let changed = conn.execute(
            "UPDATE instance_capacity_reservations SET compute_active = 0 WHERE instance_id = ?1 AND compute_active = 1",
            [instance_id.to_string()],
        )?;
        Ok(changed == 1)
    }

    /// Release virtual disk capacity only after the managed overlay is removed.
    pub fn release_disk_capacity(
        &self,
        instance_id: InstanceId,
    ) -> Result<bool, TenancyStoreError> {
        let conn = self
            .connection
            .lock()
            .map_err(|_| TenancyStoreError::LockPoisoned)?;
        let changed = conn.execute(
            "UPDATE instance_capacity_reservations SET disk_active = 0 WHERE instance_id = ?1 AND disk_active = 1",
            [instance_id.to_string()],
        )?;
        Ok(changed == 1)
    }

    /// Release compute capacity only while the caller owns the live operation
    /// lease for this instance. This prevents an expired worker from reclaiming
    /// capacity after another worker has taken over recovery.
    pub fn release_compute_capacity_claim(
        &self,
        operation_id: OperationId,
        worker_id: &str,
        instance_id: InstanceId,
    ) -> Result<bool, TenancyStoreError> {
        self.release_capacity_claim(operation_id, worker_id, instance_id, true)
    }

    /// Release disk capacity only while the caller owns the live operation
    /// lease for this instance and has independently verified the overlay gone.
    pub fn release_disk_capacity_claim(
        &self,
        operation_id: OperationId,
        worker_id: &str,
        instance_id: InstanceId,
    ) -> Result<bool, TenancyStoreError> {
        self.release_capacity_claim(operation_id, worker_id, instance_id, false)
    }

    fn release_capacity_claim(
        &self,
        operation_id: OperationId,
        worker_id: &str,
        instance_id: InstanceId,
        compute: bool,
    ) -> Result<bool, TenancyStoreError> {
        if worker_id.trim().is_empty() || worker_id.len() > 128 {
            return Err(TenancyStoreError::InvalidOperationLease);
        }
        let mut conn = self
            .connection
            .lock()
            .map_err(|_| TenancyStoreError::LockPoisoned)?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let owned: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM operations WHERE id = ?1 AND instance_id = ?2
             AND kind = 'provision_instance' AND status = 'running' AND lease_owner = ?3
             AND lease_expires_at_unix > ?4)",
            params![
                operation_id.to_string(),
                instance_id.to_string(),
                worker_id,
                to_sql_u64(now_unix())
            ],
            |row| row.get(0),
        )?;
        if !owned {
            return Err(TenancyStoreError::OperationClaimLost);
        }
        let sql = if compute {
            "UPDATE instance_capacity_reservations SET compute_active = 0
             WHERE instance_id = ?1 AND compute_active = 1"
        } else {
            "UPDATE instance_capacity_reservations SET disk_active = 0
             WHERE instance_id = ?1 AND disk_active = 1"
        };
        let changed = tx.execute(sql, [instance_id.to_string()])?;
        tx.commit()?;
        Ok(changed == 1)
    }

    pub fn get_disk_allocation(
        &self,
        instance_id: InstanceId,
    ) -> Result<DiskAllocation, TenancyStoreError> {
        let conn = self
            .connection
            .lock()
            .map_err(|_| TenancyStoreError::LockPoisoned)?;
        let document: Option<String> = conn
            .query_row(
                "SELECT document FROM disk_allocations WHERE instance_id = ?1",
                [instance_id.to_string()],
                |row| row.get(0),
            )
            .optional()?;
        Ok(serde_json::from_str(
            &document.ok_or(TenancyStoreError::NotFound)?,
        )?)
    }

    /// Advance the durable overlay journal. Only the worker that owns the
    /// provisioning operation should call this method.
    pub fn transition_disk_allocation(
        &self,
        operation_id: OperationId,
        worker_id: &str,
        instance_id: InstanceId,
        next: DiskAllocationStatus,
    ) -> Result<DiskAllocation, TenancyStoreError> {
        if worker_id.trim().is_empty() || worker_id.len() > 128 {
            return Err(TenancyStoreError::InvalidOperationLease);
        }
        let mut conn = self
            .connection
            .lock()
            .map_err(|_| TenancyStoreError::LockPoisoned)?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let now = now_unix();
        let operation_exists: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM operations WHERE id = ?1 AND instance_id = ?2
             AND kind = 'provision_instance' AND status = 'running'
             AND lease_owner = ?3 AND lease_expires_at_unix > ?4)",
            params![
                operation_id.to_string(),
                instance_id.to_string(),
                worker_id,
                to_sql_u64(now)
            ],
            |row| row.get(0),
        )?;
        if !operation_exists {
            return Err(TenancyStoreError::OperationClaimLost);
        }
        let document: Option<String> = tx
            .query_row(
                "SELECT document FROM disk_allocations WHERE instance_id = ?1",
                [instance_id.to_string()],
                |row| row.get(0),
            )
            .optional()?;
        let mut allocation: DiskAllocation =
            serde_json::from_str(&document.ok_or(TenancyStoreError::NotFound)?)?;
        let valid = matches!(
            (&allocation.status, &next),
            (
                DiskAllocationStatus::Reserved,
                DiskAllocationStatus::Creating | DiskAllocationStatus::Failed
            ) | (
                DiskAllocationStatus::Creating,
                DiskAllocationStatus::Allocated | DiskAllocationStatus::Failed
            )
        );
        if !valid {
            return Err(TenancyStoreError::InvalidDiskAllocationTransition);
        }
        allocation.status = next.clone();
        allocation.updated_at_unix = now_unix();
        let status = match next {
            DiskAllocationStatus::Reserved => "reserved",
            DiskAllocationStatus::Creating => "creating",
            DiskAllocationStatus::Allocated => "allocated",
            DiskAllocationStatus::Failed => "failed",
        };
        tx.execute(
            "UPDATE disk_allocations SET status = ?2, document = ?3 WHERE instance_id = ?1",
            params![
                instance_id.to_string(),
                status,
                serde_json::to_string(&allocation)?
            ],
        )?;
        tx.commit()?;
        Ok(allocation)
    }

    /// List reservations that require filesystem reconciliation after a crash.
    pub fn list_incomplete_disk_allocations(
        &self,
    ) -> Result<Vec<DiskAllocation>, TenancyStoreError> {
        let conn = self
            .connection
            .lock()
            .map_err(|_| TenancyStoreError::LockPoisoned)?;
        let mut statement = conn.prepare(
            "SELECT document FROM disk_allocations WHERE status IN ('reserved', 'creating') ORDER BY created_at_unix"
        )?;
        let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
        let mut allocations = Vec::new();
        for row in rows {
            allocations.push(serde_json::from_str(&row?)?);
        }
        Ok(allocations)
    }

    pub fn register_managed_image(
        &self,
        mut image: ManagedImage,
    ) -> Result<ManagedImage, TenancyStoreError> {
        image
            .validate()
            .map_err(|error| TenancyStoreError::Validation(error.to_string()))?;
        if !image.backing_path.is_file() {
            return Err(TenancyStoreError::Validation(
                "managed image backing path must be an existing regular file".into(),
            ));
        }
        image.backing_path = image
            .backing_path
            .canonicalize()
            .map_err(|error| TenancyStoreError::Validation(error.to_string()))?;
        let actual = sha256_file(&image.backing_path)?;
        if !actual.eq_ignore_ascii_case(&image.sha256) {
            return Err(TenancyStoreError::ImageDigestMismatch);
        }
        image.sha256 = actual;
        let conn = self
            .connection
            .lock()
            .map_err(|_| TenancyStoreError::LockPoisoned)?;
        conn.execute(
            "INSERT INTO image_catalog (reference, enabled, document) VALUES (?1, ?2, ?3)",
            params![
                image.reference,
                image.enabled,
                serde_json::to_string(&image)?
            ],
        )?;
        Ok(image)
    }

    /// Resolve an opaque image reference and re-verify the backing file digest.
    pub fn resolve_managed_image(
        &self,
        reference: &str,
    ) -> Result<ManagedImage, TenancyStoreError> {
        let conn = self
            .connection
            .lock()
            .map_err(|_| TenancyStoreError::LockPoisoned)?;
        let document: Option<String> = conn
            .query_row(
                "SELECT document FROM image_catalog WHERE reference = ?1 AND enabled = 1",
                [reference],
                |row| row.get(0),
            )
            .optional()?;
        let image: ManagedImage =
            serde_json::from_str(&document.ok_or(TenancyStoreError::ImageNotFound)?)?;
        drop(conn);
        let actual = sha256_file(&image.backing_path)?;
        if !actual.eq_ignore_ascii_case(&image.sha256) {
            return Err(TenancyStoreError::ImageDigestMismatch);
        }
        Ok(image)
    }

    /// Resolve and validate the catalog image selected by an instance request.
    /// The returned metadata is digest-verified by resolve_managed_image and
    /// checked against the guest OS and guest-visible disk capacity.
    pub fn resolve_image_for_instance(
        &self,
        spec: &InstanceSpec,
    ) -> Result<ManagedImage, TenancyStoreError> {
        let image = self.resolve_managed_image(&spec.image_reference)?;
        image
            .validate_for_instance(spec)
            .map_err(|error| TenancyStoreError::Validation(error.to_string()))?;
        Ok(image)
    }

    pub fn list_managed_images(&self) -> Result<Vec<ManagedImage>, TenancyStoreError> {
        let conn = self
            .connection
            .lock()
            .map_err(|_| TenancyStoreError::LockPoisoned)?;
        let mut statement = conn
            .prepare("SELECT document FROM image_catalog WHERE enabled = 1 ORDER BY reference")?;
        let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
        let mut images = Vec::new();
        for row in rows {
            images.push(serde_json::from_str(&row?)?);
        }
        Ok(images)
    }

    pub fn register_workload(
        &self,
        workload: WorkloadIdentity,
    ) -> Result<WorkloadIdentity, TenancyStoreError> {
        workload
            .validate()
            .map_err(|error| TenancyStoreError::Validation(error.to_string()))?;
        let mut conn = self
            .connection
            .lock()
            .map_err(|_| TenancyStoreError::LockPoisoned)?;
        let tx = conn.transaction()?;
        let tenant_row: Option<(i64, String)> = tx
            .query_row(
                "SELECT a.enabled, t.document FROM applications a
             INNER JOIN tenants t ON t.application_id = a.id
             WHERE a.id = ?1 AND t.id = ?2",
                params![
                    workload.application_id.to_string(),
                    workload.tenant_id.to_string()
                ],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        let (application_enabled, tenant_document) =
            tenant_row.ok_or(TenancyStoreError::TenantScopeMismatch)?;
        let tenant: Tenant = serde_json::from_str(&tenant_document)?;
        if application_enabled == 0 {
            return Err(TenancyStoreError::ApplicationDisabled);
        }
        if !tenant.enabled {
            return Err(TenancyStoreError::Disabled);
        }
        tx.execute(
            "INSERT INTO workloads (id, application_id, tenant_id, document)
             VALUES (?1, ?2, ?3, ?4)",
            params![
                workload.id.to_string(),
                workload.application_id.to_string(),
                workload.tenant_id.to_string(),
                serde_json::to_string(&workload)?
            ],
        )?;
        tx.commit()?;
        Ok(workload)
    }

    /// Revalidate that the application and tenant are enabled before a
    /// queued provisioning operation performs host-side work.
    pub fn ensure_tenant_enabled(
        &self,
        application_id: ApplicationId,
        tenant_id: TenantId,
    ) -> Result<(), TenancyStoreError> {
        let conn = self
            .connection
            .lock()
            .map_err(|_| TenancyStoreError::LockPoisoned)?;
        let row: Option<(i64, String)> = conn
            .query_row(
                "SELECT a.enabled, t.document FROM applications a
             INNER JOIN tenants t ON t.application_id = a.id
             WHERE a.id = ?1 AND t.id = ?2",
                params![application_id.to_string(), tenant_id.to_string()],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        let (application_enabled, tenant_document) = row.ok_or(TenancyStoreError::NotFound)?;
        if application_enabled == 0 {
            return Err(TenancyStoreError::ApplicationDisabled);
        }
        let tenant: Tenant = serde_json::from_str(&tenant_document)?;
        if !tenant.enabled {
            return Err(TenancyStoreError::Disabled);
        }
        Ok(())
    }

    /// Assigns a stable host port for this instance's SSH forward the first
    /// time it is needed and returns it. Ports come from a fixed private range
    /// and are never reused while another live instance still holds them.
    pub fn allocate_ssh_port(&self, instance_id: InstanceId) -> Result<u16, TenancyStoreError> {
        const PORT_BASE: u16 = 2300;
        const PORT_COUNT: u16 = 100;
        let conn = self
            .connection
            .lock()
            .map_err(|_| TenancyStoreError::LockPoisoned)?;
        let mut statement = conn.prepare("SELECT id, document FROM instances")?;
        let rows = statement.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        let mut used = std::collections::BTreeSet::new();
        let mut own: Option<Instance> = None;
        for row in rows {
            let (id, document) = row?;
            let instance: Instance = serde_json::from_str(&document)?;
            if instance.state == InstanceState::Deleted {
                continue;
            }
            if let Some(port) = instance.ssh_host_port {
                used.insert(port);
            }
            if id == instance_id.to_string() {
                own = Some(instance);
            }
        }
        let mut instance = own.ok_or(TenancyStoreError::NotFound)?;
        if let Some(port) = instance.ssh_host_port {
            return Ok(port);
        }
        let port = (PORT_BASE..PORT_BASE + PORT_COUNT)
            .find(|port| !used.contains(port))
            .ok_or_else(|| {
                TenancyStoreError::Validation("no free SSH port in the private range".to_owned())
            })?;
        instance.ssh_host_port = Some(port);
        conn.execute(
            "UPDATE instances SET document = ?1 WHERE id = ?2",
            params![serde_json::to_string(&instance)?, instance_id.to_string()],
        )?;
        Ok(port)
    }

    /// Record the host SSH port a volume-backed instance is reachable on so the
    /// instance view matches the volume's stable address.
    pub fn bind_instance_ssh_port(
        &self,
        instance_id: InstanceId,
        port: u16,
    ) -> Result<(), TenancyStoreError> {
        let conn = self
            .connection
            .lock()
            .map_err(|_| TenancyStoreError::LockPoisoned)?;
        let document: Option<String> = conn
            .query_row(
                "SELECT document FROM instances WHERE id = ?1",
                [instance_id.to_string()],
                |row| row.get(0),
            )
            .optional()?;
        let mut instance: Instance =
            serde_json::from_str(&document.ok_or(TenancyStoreError::NotFound)?)?;
        instance.ssh_host_port = Some(port);
        conn.execute(
            "UPDATE instances SET document = ?1 WHERE id = ?2",
            params![serde_json::to_string(&instance)?, instance_id.to_string()],
        )?;
        Ok(())
    }

    pub fn get_instance(
        &self,
        application_id: ApplicationId,
        tenant_id: TenantId,
        instance_id: InstanceId,
    ) -> Result<Instance, TenancyStoreError> {
        let conn = self
            .connection
            .lock()
            .map_err(|_| TenancyStoreError::LockPoisoned)?;
        let document: Option<String> = conn
            .query_row(
                "SELECT document FROM instances
             WHERE id = ?1 AND application_id = ?2 AND tenant_id = ?3",
                params![
                    instance_id.to_string(),
                    application_id.to_string(),
                    tenant_id.to_string()
                ],
                |row| row.get(0),
            )
            .optional()?;
        Ok(serde_json::from_str(
            &document.ok_or(TenancyStoreError::NotFound)?,
        )?)
    }

    /// Lists every instance owned by the tenant, most recently created first.
    pub fn list_instances(
        &self,
        application_id: ApplicationId,
        tenant_id: TenantId,
    ) -> Result<Vec<Instance>, TenancyStoreError> {
        let conn = self
            .connection
            .lock()
            .map_err(|_| TenancyStoreError::LockPoisoned)?;
        let mut statement = conn.prepare(
            "SELECT document FROM instances
             WHERE application_id = ?1 AND tenant_id = ?2
             ORDER BY rowid DESC",
        )?;
        let rows = statement.query_map(
            params![application_id.to_string(), tenant_id.to_string()],
            |row| row.get::<_, String>(0),
        )?;
        let mut instances = Vec::new();
        for row in rows {
            instances.push(serde_json::from_str(&row?)?);
        }
        Ok(instances)
    }

    /// Lists operations for the tenant, optionally restricted to one instance.
    pub fn list_operations(
        &self,
        application_id: ApplicationId,
        tenant_id: TenantId,
        instance_id: Option<InstanceId>,
    ) -> Result<Vec<ProvisioningOperation>, TenancyStoreError> {
        let conn = self
            .connection
            .lock()
            .map_err(|_| TenancyStoreError::LockPoisoned)?;
        let mut operations = Vec::new();
        match instance_id {
            Some(instance_id) => {
                let mut statement = conn.prepare(
                    "SELECT document FROM operations
                     WHERE application_id = ?1 AND tenant_id = ?2 AND instance_id = ?3
                     ORDER BY rowid DESC",
                )?;
                let rows = statement.query_map(
                    params![
                        application_id.to_string(),
                        tenant_id.to_string(),
                        instance_id.to_string()
                    ],
                    |row| row.get::<_, String>(0),
                )?;
                for row in rows {
                    operations.push(serde_json::from_str(&row?)?);
                }
            }
            None => {
                let mut statement = conn.prepare(
                    "SELECT document FROM operations
                     WHERE application_id = ?1 AND tenant_id = ?2
                     ORDER BY rowid DESC LIMIT 200",
                )?;
                let rows = statement.query_map(
                    params![application_id.to_string(), tenant_id.to_string()],
                    |row| row.get::<_, String>(0),
                )?;
                for row in rows {
                    operations.push(serde_json::from_str(&row?)?);
                }
            }
        }
        Ok(operations)
    }
    pub fn get_operation(
        &self,
        application_id: ApplicationId,
        tenant_id: TenantId,
        operation_id: OperationId,
    ) -> Result<ProvisioningOperation, TenancyStoreError> {
        let conn = self
            .connection
            .lock()
            .map_err(|_| TenancyStoreError::LockPoisoned)?;
        let document: Option<String> = conn
            .query_row(
                "SELECT document FROM operations
             WHERE id = ?1 AND application_id = ?2 AND tenant_id = ?3",
                params![
                    operation_id.to_string(),
                    application_id.to_string(),
                    tenant_id.to_string()
                ],
                |row| row.get(0),
            )
            .optional()?;
        Ok(serde_json::from_str(
            &document.ok_or(TenancyStoreError::NotFound)?,
        )?)
    }

    /// Fetches the most recent provisioning operation recorded for an instance.
    pub fn get_instance_operation(
        &self,
        application_id: ApplicationId,
        tenant_id: TenantId,
        instance_id: InstanceId,
    ) -> Result<ProvisioningOperation, TenancyStoreError> {
        let conn = self
            .connection
            .lock()
            .map_err(|_| TenancyStoreError::LockPoisoned)?;
        let document: Option<String> = conn
            .query_row(
                "SELECT document FROM operations
             WHERE instance_id = ?1 AND application_id = ?2 AND tenant_id = ?3
             ORDER BY created_at_unix DESC LIMIT 1",
                params![
                    instance_id.to_string(),
                    application_id.to_string(),
                    tenant_id.to_string()
                ],
                |row| row.get(0),
            )
            .optional()?;
        Ok(serde_json::from_str(
            &document.ok_or(TenancyStoreError::NotFound)?,
        )?)
    }

    pub fn transition_instance(
        &self,
        application_id: ApplicationId,
        tenant_id: TenantId,
        instance_id: InstanceId,
        next: InstanceState,
        error: Option<String>,
    ) -> Result<Instance, TenancyStoreError> {
        let mut conn = self
            .connection
            .lock()
            .map_err(|_| TenancyStoreError::LockPoisoned)?;
        let tx = conn.transaction()?;
        let document: Option<String> = tx
            .query_row(
                "SELECT document FROM instances
             WHERE id = ?1 AND application_id = ?2 AND tenant_id = ?3",
                params![
                    instance_id.to_string(),
                    application_id.to_string(),
                    tenant_id.to_string()
                ],
                |row| row.get(0),
            )
            .optional()?;
        let mut instance: Instance =
            serde_json::from_str(&document.ok_or(TenancyStoreError::NotFound)?)?;
        if !valid_instance_transition(instance.state, next) {
            return Err(TenancyStoreError::InvalidInstanceTransition);
        }
        if next == InstanceState::Ready {
            let runtime_bound: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM runtime_bindings WHERE instance_id = ?1)",
                [instance_id.to_string()],
                |row| row.get(0),
            )?;
            let capacity_reserved: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM instance_capacity_reservations
                 WHERE instance_id = ?1 AND compute_active = 1 AND disk_active = 1)",
                [instance_id.to_string()],
                |row| row.get(0),
            )?;
            if !runtime_bound || !capacity_reserved {
                return Err(TenancyStoreError::Validation(
                    "runtime binding and active capacity reservation are required before Ready"
                        .into(),
                ));
            }
        }
        instance.state = next;
        instance.updated_at_unix = now_unix();
        tx.execute(
            "UPDATE instances SET document = ?1 WHERE id = ?2 AND application_id = ?3 AND tenant_id = ?4",
            params![serde_json::to_string(&instance)?, instance_id.to_string(),
                application_id.to_string(), tenant_id.to_string()],
        )?;

        let operation_doc: Option<String> = tx
            .query_row(
                "SELECT document FROM operations
             WHERE instance_id = ?1 AND application_id = ?2 AND tenant_id = ?3
             ORDER BY rowid DESC LIMIT 1",
                params![
                    instance_id.to_string(),
                    application_id.to_string(),
                    tenant_id.to_string()
                ],
                |row| row.get(0),
            )
            .optional()?;
        if let Some(document) = operation_doc {
            let mut operation: ProvisioningOperation = serde_json::from_str(&document)?;
            operation.updated_at_unix = now_unix();
            operation.error = error;
            operation.status = match next {
                InstanceState::Ready | InstanceState::Stopped | InstanceState::Deleted => {
                    OperationStatus::Succeeded
                }
                InstanceState::Failed => OperationStatus::Failed,
                InstanceState::Provisioning
                | InstanceState::Starting
                | InstanceState::Recovering => OperationStatus::Running,
                InstanceState::Busy | InstanceState::Stopping | InstanceState::Deleting => {
                    operation.status
                }
            };
            tx.execute(
                "UPDATE operations SET status = ?1, document = ?2 WHERE id = ?3",
                params![
                    format!("{:?}", operation.status).to_lowercase(),
                    serde_json::to_string(&operation)?,
                    operation.id.to_string()
                ],
            )?;
        }
        tx.commit()?;
        Ok(instance)
    }

    /// Atomically claim the oldest accepted operation or a running operation
    /// whose lease has expired. SQLite's IMMEDIATE transaction serializes claims
    /// across daemon processes sharing this database.
    /// Queue a durable lifecycle operation (start, stop or delete) for a
    /// tenant instance. Duplicate requests are coalesced: while an operation of
    /// the same kind is still accepted or running its record is returned
    /// unchanged, so retries are safe.
    pub fn enqueue_lifecycle_operation(
        &self,
        application_id: ApplicationId,
        tenant_id: TenantId,
        instance_id: InstanceId,
        kind: &str,
    ) -> Result<ProvisioningOperation, TenancyStoreError> {
        if !matches!(kind, "start_instance" | "stop_instance" | "delete_instance") {
            return Err(TenancyStoreError::Validation(
                "unsupported lifecycle operation kind".into(),
            ));
        }
        self.ensure_tenant_enabled(application_id, tenant_id)?;
        let mut conn = self
            .connection
            .lock()
            .map_err(|_| TenancyStoreError::LockPoisoned)?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let instance_document: Option<String> = tx
            .query_row(
                "SELECT document FROM instances WHERE id = ?1 AND application_id = ?2 AND tenant_id = ?3",
                params![
                    instance_id.to_string(),
                    application_id.to_string(),
                    tenant_id.to_string()
                ],
                |row| row.get(0),
            )
            .optional()?;
        let instance: Instance =
            serde_json::from_str(&instance_document.ok_or(TenancyStoreError::NotFound)?)?;
        match kind {
            "start_instance" => {
                if instance.state != InstanceState::Stopped {
                    return Err(TenancyStoreError::Validation(
                        "instance can only be started from the stopped state".into(),
                    ));
                }
            }
            "stop_instance" => {
                if !matches!(instance.state, InstanceState::Ready | InstanceState::Busy) {
                    return Err(TenancyStoreError::Validation(
                        "instance can only be stopped from the ready or busy state".into(),
                    ));
                }
            }
            _ => {
                if instance.state == InstanceState::Deleted {
                    return Err(TenancyStoreError::Validation(
                        "instance is already deleted".into(),
                    ));
                }
            }
        }
        let pending: Option<String> = tx
            .query_row(
                "SELECT document FROM operations WHERE instance_id = ?1 AND kind = ?2
                 AND status IN ('accepted', 'running') ORDER BY created_at_unix DESC, rowid DESC LIMIT 1",
                params![instance_id.to_string(), kind],
                |row| row.get(0),
            )
            .optional()?;
        if let Some(document) = pending {
            let operation: ProvisioningOperation = serde_json::from_str(&document)?;
            tx.commit()?;
            return Ok(operation);
        }
        let busy: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM operations WHERE instance_id = ?1
             AND status IN ('accepted', 'running'))",
            [instance_id.to_string()],
            |row| row.get(0),
        )?;
        if busy {
            return Err(TenancyStoreError::Validation(
                "another operation is already pending for this instance".into(),
            ));
        }
        let now = now_unix();
        let operation = ProvisioningOperation {
            id: OperationId::new(),
            application_id,
            tenant_id,
            instance_id,
            kind: kind.to_owned(),
            status: OperationStatus::Accepted,
            created_at_unix: now,
            updated_at_unix: now,
            error: None,
        };
        tx.execute(
            "INSERT INTO operations
             (id, application_id, tenant_id, instance_id, status, document, created_at_unix, kind)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                operation.id.to_string(),
                application_id.to_string(),
                tenant_id.to_string(),
                instance_id.to_string(),
                "accepted",
                serde_json::to_string(&operation)?,
                to_sql_u64(now),
                operation.kind.clone()
            ],
        )?;
        tx.commit()?;
        Ok(operation)
    }

    /// Move an instance to a new state while the caller still owns a live
    /// lifecycle operation lease. Used for intermediate states such as
    /// Stopping, so a failed worker never leaves a dangling transition.
    pub fn transition_lifecycle_claim(
        &self,
        operation_id: OperationId,
        worker_id: &str,
        next: InstanceState,
    ) -> Result<Instance, TenancyStoreError> {
        if worker_id.trim().is_empty() || worker_id.len() > 128 {
            return Err(TenancyStoreError::InvalidOperationLease);
        }
        let mut conn = self
            .connection
            .lock()
            .map_err(|_| TenancyStoreError::LockPoisoned)?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let now = now_unix();
        let document: Option<String> = tx
            .query_row(
                "SELECT document FROM operations WHERE id = ?1 AND lease_owner = ?2
                 AND status = 'running' AND lease_expires_at_unix > ?3",
                params![operation_id.to_string(), worker_id, to_sql_u64(now)],
                |row| row.get(0),
            )
            .optional()?;
        let operation: ProvisioningOperation =
            serde_json::from_str(&document.ok_or(TenancyStoreError::OperationClaimLost)?)?;
        if !matches!(
            operation.kind.as_str(),
            "start_instance" | "stop_instance" | "delete_instance"
        ) {
            return Err(TenancyStoreError::InvalidOperationLease);
        }
        let instance_document: Option<String> = tx
            .query_row(
                "SELECT document FROM instances WHERE id = ?1 AND application_id = ?2 AND tenant_id = ?3",
                params![
                    operation.instance_id.to_string(),
                    operation.application_id.to_string(),
                    operation.tenant_id.to_string()
                ],
                |row| row.get(0),
            )
            .optional()?;
        let mut instance: Instance =
            serde_json::from_str(&instance_document.ok_or(TenancyStoreError::NotFound)?)?;
        if instance.state == next {
            tx.commit()?;
            return Ok(instance);
        }
        if !valid_instance_transition(instance.state, next) {
            return Err(TenancyStoreError::InvalidInstanceTransition);
        }
        instance.state = next;
        instance.updated_at_unix = now;
        tx.execute(
            "UPDATE instances SET document = ?1 WHERE id = ?2 AND application_id = ?3 AND tenant_id = ?4",
            params![
                serde_json::to_string(&instance)?,
                instance.id.to_string(),
                operation.application_id.to_string(),
                operation.tenant_id.to_string()
            ],
        )?;
        tx.commit()?;
        Ok(instance)
    }

    /// Finish a claimed lifecycle operation. A successful delete also retires
    /// the runtime binding, capacity reservation and disk journal so a deleted
    /// instance holds no host resources.
    pub fn complete_lifecycle_claim(
        &self,
        operation_id: OperationId,
        worker_id: &str,
        next: InstanceState,
        error: Option<String>,
    ) -> Result<Instance, TenancyStoreError> {
        if worker_id.trim().is_empty() || worker_id.len() > 128 {
            return Err(TenancyStoreError::InvalidOperationLease);
        }
        let failed = error.is_some();
        let mut conn = self
            .connection
            .lock()
            .map_err(|_| TenancyStoreError::LockPoisoned)?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let now = now_unix();
        let document: Option<String> = tx
            .query_row(
                "SELECT document FROM operations WHERE id = ?1 AND lease_owner = ?2
                 AND status = 'running' AND lease_expires_at_unix > ?3",
                params![operation_id.to_string(), worker_id, to_sql_u64(now)],
                |row| row.get(0),
            )
            .optional()?;
        let mut operation: ProvisioningOperation =
            serde_json::from_str(&document.ok_or(TenancyStoreError::OperationClaimLost)?)?;
        if !matches!(
            operation.kind.as_str(),
            "start_instance" | "stop_instance" | "delete_instance"
        ) {
            return Err(TenancyStoreError::InvalidOperationLease);
        }
        let instance_document: Option<String> = tx
            .query_row(
                "SELECT document FROM instances WHERE id = ?1 AND application_id = ?2 AND tenant_id = ?3",
                params![
                    operation.instance_id.to_string(),
                    operation.application_id.to_string(),
                    operation.tenant_id.to_string()
                ],
                |row| row.get(0),
            )
            .optional()?;
        let mut instance: Instance =
            serde_json::from_str(&instance_document.ok_or(TenancyStoreError::NotFound)?)?;
        let target = if failed { InstanceState::Failed } else { next };
        if instance.state != target {
            if !valid_instance_transition(instance.state, target) {
                if !failed {
                    return Err(TenancyStoreError::InvalidInstanceTransition);
                }
                operation.status = OperationStatus::Failed;
            } else {
                instance.state = target;
                instance.updated_at_unix = now;
            }
        }
        if !failed && target == InstanceState::Deleted {
            tx.execute(
                "DELETE FROM runtime_bindings WHERE instance_id = ?1",
                [instance.id.to_string()],
            )?;
            tx.execute(
                "DELETE FROM instance_capacity_reservations WHERE instance_id = ?1",
                [instance.id.to_string()],
            )?;
            tx.execute(
                "DELETE FROM disk_allocations WHERE instance_id = ?1",
                [instance.id.to_string()],
            )?;
        }
        operation.status = if failed {
            OperationStatus::Failed
        } else {
            OperationStatus::Succeeded
        };
        operation.updated_at_unix = now;
        operation.error = error;
        tx.execute(
            "UPDATE instances SET document = ?1 WHERE id = ?2 AND application_id = ?3 AND tenant_id = ?4",
            params![
                serde_json::to_string(&instance)?,
                instance.id.to_string(),
                operation.application_id.to_string(),
                operation.tenant_id.to_string()
            ],
        )?;
        let changed = tx.execute(
            "UPDATE operations SET status = ?1, document = ?2, lease_owner = NULL,
             lease_expires_at_unix = 0 WHERE id = ?3 AND status = 'running'
             AND lease_owner = ?4 AND lease_expires_at_unix > ?5",
            params![
                if failed { "failed" } else { "succeeded" },
                serde_json::to_string(&operation)?,
                operation_id.to_string(),
                worker_id,
                to_sql_u64(now)
            ],
        )?;
        if changed != 1 {
            return Err(TenancyStoreError::OperationClaimLost);
        }
        tx.commit()?;
        Ok(instance)
    }

    pub fn claim_next_operation(
        &self,
        worker_id: &str,
        lease_seconds: u64,
    ) -> Result<Option<OperationClaim>, TenancyStoreError> {
        if worker_id.trim().is_empty() || worker_id.len() > 128 || lease_seconds == 0 {
            return Err(TenancyStoreError::InvalidOperationLease);
        }
        let mut conn = self
            .connection
            .lock()
            .map_err(|_| TenancyStoreError::LockPoisoned)?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let now = now_unix();
        let candidate: Option<(String, String)> = tx
            .query_row(
                "SELECT id, document FROM operations
             WHERE status = 'accepted' OR (status = 'running' AND lease_expires_at_unix <= ?1)
             ORDER BY created_at_unix, rowid LIMIT 1",
                [to_sql_u64(now)],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        let Some((operation_id, document)) = candidate else {
            tx.commit()?;
            return Ok(None);
        };
        let mut operation: ProvisioningOperation = serde_json::from_str(&document)?;
        if !matches!(
            operation.status,
            OperationStatus::Accepted | OperationStatus::Running
        ) {
            tx.commit()?;
            return Ok(None);
        }
        let expires = now.saturating_add(lease_seconds);
        let attempt: u64 = tx.query_row(
            "SELECT attempt_count + 1 FROM operations WHERE id = ?1",
            [&operation_id],
            |row| Ok(from_sql_u64(row.get::<_, i64>(0)?)),
        )?;
        operation.status = OperationStatus::Running;
        operation.updated_at_unix = now;
        operation.error = None;
        tx.execute(
            "UPDATE operations SET status = 'running', document = ?1,
             lease_owner = ?2, lease_expires_at_unix = ?3, attempt_count = ?4
             WHERE id = ?5",
            params![
                serde_json::to_string(&operation)?,
                worker_id,
                to_sql_u64(expires),
                to_sql_u64(attempt),
                operation_id
            ],
        )?;
        tx.commit()?;
        Ok(Some(OperationClaim {
            operation,
            lease_owner: worker_id.to_owned(),
            lease_expires_at_unix: expires,
            attempt,
        }))
    }

    /// Extend a running operation's lease only while the caller still owns it
    /// and the existing lease has not expired. This prevents a stale worker from
    /// reviving a claim after another worker is eligible to reclaim it.
    pub fn renew_operation_claim(
        &self,
        operation_id: OperationId,
        worker_id: &str,
        lease_seconds: u64,
    ) -> Result<u64, TenancyStoreError> {
        if worker_id.trim().is_empty() || worker_id.len() > 128 || lease_seconds == 0 {
            return Err(TenancyStoreError::InvalidOperationLease);
        }
        let mut conn = self
            .connection
            .lock()
            .map_err(|_| TenancyStoreError::LockPoisoned)?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let now = now_unix();
        let expires = now.saturating_add(lease_seconds);
        let changed = tx.execute(
            "UPDATE operations SET lease_expires_at_unix = ?1
             WHERE id = ?2 AND status = 'running' AND lease_owner = ?3
               AND lease_expires_at_unix > ?4",
            params![
                to_sql_u64(expires),
                operation_id.to_string(),
                worker_id,
                to_sql_u64(now)
            ],
        )?;
        if changed != 1 {
            return Err(TenancyStoreError::OperationClaimLost);
        }
        tx.commit()?;
        Ok(expires)
    }

    /// Release a claim after a worker determines it cannot proceed. The operation
    /// returns to accepted only if the caller still owns the current lease.
    pub fn release_operation_claim(
        &self,
        operation_id: OperationId,
        worker_id: &str,
    ) -> Result<bool, TenancyStoreError> {
        let mut conn = self
            .connection
            .lock()
            .map_err(|_| TenancyStoreError::LockPoisoned)?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let now = now_unix();
        let document: Option<String> = tx
            .query_row(
                "SELECT document FROM operations WHERE id = ?1 AND lease_owner = ?2
             AND status = 'running' AND lease_expires_at_unix > ?3",
                params![operation_id.to_string(), worker_id, to_sql_u64(now)],
                |row| row.get(0),
            )
            .optional()?;
        let Some(document) = document else {
            tx.commit()?;
            return Ok(false);
        };
        let mut operation: ProvisioningOperation = serde_json::from_str(&document)?;
        operation.status = OperationStatus::Accepted;
        operation.updated_at_unix = now;
        let changed = tx.execute(
            "UPDATE operations SET status = 'accepted', document = ?1,
             lease_owner = NULL, lease_expires_at_unix = 0 WHERE id = ?2 AND lease_owner = ?3 AND lease_expires_at_unix > ?4",
            params![serde_json::to_string(&operation)?, operation_id.to_string(), worker_id, to_sql_u64(now)],
        )?;
        tx.commit()?;
        Ok(changed == 1)
    }

    /// Fail a provisioning operation and its logical instance atomically.
    /// Successful activation must use complete_provisioning_claim so runtime
    /// binding, capacity checks, and Ready state cannot be separated.
    pub fn complete_operation_claim(
        &self,
        operation_id: OperationId,
        worker_id: &str,
        next: InstanceState,
        error: Option<String>,
    ) -> Result<Instance, TenancyStoreError> {
        if worker_id.trim().is_empty()
            || worker_id.len() > 128
            || next != InstanceState::Failed
            || error.as_deref().unwrap_or("").trim().is_empty()
        {
            return Err(TenancyStoreError::InvalidOperationLease);
        }
        let mut conn = self
            .connection
            .lock()
            .map_err(|_| TenancyStoreError::LockPoisoned)?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let now = now_unix();
        let document: Option<String> = tx
            .query_row(
                "SELECT document FROM operations WHERE id = ?1 AND lease_owner = ?2
             AND status = 'running' AND lease_expires_at_unix > ?3",
                params![operation_id.to_string(), worker_id, to_sql_u64(now)],
                |row| row.get(0),
            )
            .optional()?;
        let mut operation: ProvisioningOperation =
            serde_json::from_str(&document.ok_or(TenancyStoreError::OperationClaimLost)?)?;
        if operation.kind != "provision_instance" {
            return Err(TenancyStoreError::InvalidOperationLease);
        }
        let instance_doc: Option<String> = tx.query_row(
            "SELECT document FROM instances WHERE id = ?1 AND application_id = ?2 AND tenant_id = ?3",
            params![operation.instance_id.to_string(), operation.application_id.to_string(), operation.tenant_id.to_string()],
            |row| row.get(0),
        ).optional()?;
        let mut instance: Instance =
            serde_json::from_str(&instance_doc.ok_or(TenancyStoreError::NotFound)?)?;
        if !valid_instance_transition(instance.state, next) {
            return Err(TenancyStoreError::InvalidInstanceTransition);
        }
        instance.state = next;
        instance.updated_at_unix = now;
        operation.status = OperationStatus::Failed;
        operation.updated_at_unix = now;
        operation.error = error;
        tx.execute(
            "UPDATE instances SET document = ?1 WHERE id = ?2 AND application_id = ?3 AND tenant_id = ?4",
            params![serde_json::to_string(&instance)?, instance.id.to_string(), operation.application_id.to_string(), operation.tenant_id.to_string()],
        )?;
        let changed = tx.execute(
            "UPDATE operations SET status = ?1, document = ?2, lease_owner = NULL,
             lease_expires_at_unix = 0 WHERE id = ?3 AND status = 'running'
             AND lease_owner = ?4 AND lease_expires_at_unix > ?5",
            params![
                if next == InstanceState::Ready {
                    "succeeded"
                } else {
                    "failed"
                },
                serde_json::to_string(&operation)?,
                operation_id.to_string(),
                worker_id,
                to_sql_u64(now)
            ],
        )?;
        if changed != 1 {
            return Err(TenancyStoreError::OperationClaimLost);
        }
        tx.commit()?;
        Ok(instance)
    }

    /// Verify that a worker still owns the live provisioning lease for an instance.
    pub fn validate_operation_claim(
        &self,
        operation_id: OperationId,
        worker_id: &str,
        instance_id: InstanceId,
    ) -> Result<(), TenancyStoreError> {
        let conn = self
            .connection
            .lock()
            .map_err(|_| TenancyStoreError::LockPoisoned)?;
        let owned: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM operations WHERE id = ?1 AND instance_id = ?2
             AND kind = 'provision_instance' AND status = 'running'
             AND lease_owner = ?3 AND lease_expires_at_unix > ?4)",
            params![
                operation_id.to_string(),
                instance_id.to_string(),
                worker_id,
                to_sql_u64(now_unix())
            ],
            |row| row.get(0),
        )?;
        if owned {
            Ok(())
        } else {
            Err(TenancyStoreError::OperationClaimLost)
        }
    }

    /// Move a claimed provisioning instance into Starting. The active
    /// operation lease is checked in the same transaction as the state update.
    pub fn transition_instance_claim(
        &self,
        operation_id: OperationId,
        worker_id: &str,
        next: InstanceState,
    ) -> Result<Instance, TenancyStoreError> {
        if worker_id.trim().is_empty() || worker_id.len() > 128 || next != InstanceState::Starting {
            return Err(TenancyStoreError::InvalidOperationLease);
        }
        let mut conn = self
            .connection
            .lock()
            .map_err(|_| TenancyStoreError::LockPoisoned)?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let now = now_unix();
        let operation_document: Option<String> = tx
            .query_row(
                "SELECT document FROM operations WHERE id = ?1 AND kind = 'provision_instance'
             AND status = 'running' AND lease_owner = ?2 AND lease_expires_at_unix > ?3",
                params![operation_id.to_string(), worker_id, to_sql_u64(now)],
                |row| row.get(0),
            )
            .optional()?;
        let operation: ProvisioningOperation = serde_json::from_str(
            &operation_document.ok_or(TenancyStoreError::OperationClaimLost)?,
        )?;
        let instance_document: Option<String> = tx.query_row(
            "SELECT document FROM instances WHERE id = ?1 AND application_id = ?2 AND tenant_id = ?3",
            params![operation.instance_id.to_string(), operation.application_id.to_string(), operation.tenant_id.to_string()],
            |row| row.get(0),
        ).optional()?;
        let mut instance: Instance =
            serde_json::from_str(&instance_document.ok_or(TenancyStoreError::NotFound)?)?;
        if instance.state == next {
            tx.commit()?;
            return Ok(instance);
        }
        if !valid_instance_transition(instance.state, next) {
            return Err(TenancyStoreError::InvalidInstanceTransition);
        }
        instance.state = next;
        instance.updated_at_unix = now;
        tx.execute(
            "UPDATE instances SET document = ?1 WHERE id = ?2 AND application_id = ?3 AND tenant_id = ?4",
            params![serde_json::to_string(&instance)?, instance.id.to_string(),
                operation.application_id.to_string(), operation.tenant_id.to_string()],
        )?;
        tx.commit()?;
        Ok(instance)
    }

    /// Atomically bind the runtime VM and complete the provisioning operation.
    /// No runtime association or Ready state is committed unless the caller still
    /// owns the unexpired lease at commit time.
    pub fn complete_provisioning_claim(
        &self,
        operation_id: OperationId,
        worker_id: &str,
        runtime_vm_id: &str,
    ) -> Result<Instance, TenancyStoreError> {
        if worker_id.trim().is_empty() || worker_id.len() > 128 || runtime_vm_id.trim().is_empty() {
            return Err(TenancyStoreError::InvalidOperationLease);
        }
        let mut conn = self
            .connection
            .lock()
            .map_err(|_| TenancyStoreError::LockPoisoned)?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let now = now_unix();
        let operation_document: Option<String> = tx
            .query_row(
                "SELECT document FROM operations WHERE id = ?1 AND kind = 'provision_instance'
             AND status = 'running' AND lease_owner = ?2 AND lease_expires_at_unix > ?3",
                params![operation_id.to_string(), worker_id, to_sql_u64(now)],
                |row| row.get(0),
            )
            .optional()?;
        let mut operation: ProvisioningOperation = serde_json::from_str(
            &operation_document.ok_or(TenancyStoreError::OperationClaimLost)?,
        )?;
        let owner_status: Option<(i64, String)> = tx
            .query_row(
                "SELECT a.enabled, t.document FROM applications a
             INNER JOIN tenants t ON t.application_id = a.id
             WHERE a.id = ?1 AND t.id = ?2",
                params![
                    operation.application_id.to_string(),
                    operation.tenant_id.to_string()
                ],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        let (application_enabled, tenant_document) =
            owner_status.ok_or(TenancyStoreError::NotFound)?;
        let tenant: Tenant = serde_json::from_str(&tenant_document)?;
        if application_enabled == 0 {
            return Err(TenancyStoreError::ApplicationDisabled);
        }
        if !tenant.enabled {
            return Err(TenancyStoreError::Disabled);
        }
        let instance_document: Option<String> = tx.query_row(
            "SELECT document FROM instances WHERE id = ?1 AND application_id = ?2 AND tenant_id = ?3",
            params![operation.instance_id.to_string(), operation.application_id.to_string(), operation.tenant_id.to_string()],
            |row| row.get(0),
        ).optional()?;
        let mut instance: Instance =
            serde_json::from_str(&instance_document.ok_or(TenancyStoreError::NotFound)?)?;
        if instance.state != InstanceState::Ready
            && !valid_instance_transition(instance.state, InstanceState::Ready)
        {
            return Err(TenancyStoreError::InvalidInstanceTransition);
        }
        let capacity_reserved: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM instance_capacity_reservations
             WHERE instance_id = ?1 AND compute_active = 1 AND disk_active = 1)",
            [instance.id.to_string()],
            |row| row.get(0),
        )?;
        if !capacity_reserved {
            return Err(TenancyStoreError::Validation(
                "active host capacity reservation is required before instance activation".into(),
            ));
        }
        let existing: Option<String> = tx
            .query_row(
                "SELECT runtime_vm_id FROM runtime_bindings WHERE instance_id = ?1",
                [instance.id.to_string()],
                |row| row.get(0),
            )
            .optional()?;
        if let Some(existing_id) = existing {
            if existing_id != runtime_vm_id {
                return Err(TenancyStoreError::RuntimeBindingConflict);
            }
        } else {
            let duplicate: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM runtime_bindings WHERE runtime_vm_id = ?1)",
                [runtime_vm_id],
                |row| row.get(0),
            )?;
            if duplicate {
                return Err(TenancyStoreError::RuntimeAlreadyBound);
            }
            tx.execute(
                "INSERT INTO runtime_bindings
                 (instance_id, application_id, tenant_id, runtime_vm_id, created_at_unix)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![
                    instance.id.to_string(),
                    operation.application_id.to_string(),
                    operation.tenant_id.to_string(),
                    runtime_vm_id,
                    to_sql_u64(now)
                ],
            )?;
        }
        instance.state = InstanceState::Ready;
        instance.updated_at_unix = now;
        operation.status = OperationStatus::Succeeded;
        operation.updated_at_unix = now;
        operation.error = None;
        tx.execute(
            "UPDATE instances SET document = ?1 WHERE id = ?2",
            params![serde_json::to_string(&instance)?, instance.id.to_string()],
        )?;
        let changed = tx.execute(
            "UPDATE operations SET status = 'succeeded', document = ?1,
             lease_owner = NULL, lease_expires_at_unix = 0
             WHERE id = ?2 AND status = 'running' AND lease_owner = ?3
               AND lease_expires_at_unix > ?4",
            params![
                serde_json::to_string(&operation)?,
                operation_id.to_string(),
                worker_id,
                to_sql_u64(now)
            ],
        )?;
        if changed != 1 {
            return Err(TenancyStoreError::OperationClaimLost);
        }
        tx.commit()?;
        Ok(instance)
    }

    /// Persist the logical-instance to runtime-VM association.
    /// The binding is immutable: retries with the same value are idempotent.
    pub fn bind_runtime(
        &self,
        application_id: ApplicationId,
        tenant_id: TenantId,
        instance_id: InstanceId,
        runtime_vm_id: &str,
    ) -> Result<RuntimeBinding, TenancyStoreError> {
        if runtime_vm_id.trim().is_empty() {
            return Err(TenancyStoreError::Validation(
                "runtime VM ID cannot be empty".into(),
            ));
        }
        let mut conn = self
            .connection
            .lock()
            .map_err(|_| TenancyStoreError::LockPoisoned)?;
        let tx = conn.transaction()?;
        let exists: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM instances WHERE id = ?1 AND application_id = ?2 AND tenant_id = ?3)",
            params![instance_id.to_string(), application_id.to_string(), tenant_id.to_string()],
            |row| row.get(0),
        )?;
        if !exists {
            return Err(TenancyStoreError::NotFound);
        }

        let existing: Option<String> = tx
            .query_row(
                "SELECT runtime_vm_id FROM runtime_bindings
             WHERE instance_id = ?1 AND application_id = ?2 AND tenant_id = ?3",
                params![
                    instance_id.to_string(),
                    application_id.to_string(),
                    tenant_id.to_string()
                ],
                |row| row.get(0),
            )
            .optional()?;
        if let Some(existing_id) = existing {
            if existing_id != runtime_vm_id {
                return Err(TenancyStoreError::RuntimeBindingConflict);
            }
            let binding = RuntimeBinding {
                application_id,
                tenant_id,
                instance_id,
                runtime_vm_id: existing_id,
                created_at_unix: tx.query_row(
                    "SELECT created_at_unix FROM runtime_bindings WHERE instance_id = ?1",
                    [instance_id.to_string()],
                    |row| Ok(from_sql_u64(row.get::<_, i64>(0)?)),
                )?,
            };
            tx.commit()?;
            return Ok(binding);
        }

        let already_bound: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM runtime_bindings WHERE runtime_vm_id = ?1)",
            [runtime_vm_id],
            |row| row.get(0),
        )?;
        if already_bound {
            return Err(TenancyStoreError::RuntimeAlreadyBound);
        }

        let binding = RuntimeBinding {
            application_id,
            tenant_id,
            instance_id,
            runtime_vm_id: runtime_vm_id.to_owned(),
            created_at_unix: now_unix(),
        };
        tx.execute(
            "INSERT INTO runtime_bindings
             (instance_id, application_id, tenant_id, runtime_vm_id, created_at_unix)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                instance_id.to_string(),
                application_id.to_string(),
                tenant_id.to_string(),
                runtime_vm_id,
                to_sql_u64(binding.created_at_unix)
            ],
        )?;
        tx.commit()?;
        Ok(binding)
    }

    pub fn get_runtime_binding(
        &self,
        application_id: ApplicationId,
        tenant_id: TenantId,
        instance_id: InstanceId,
    ) -> Result<RuntimeBinding, TenancyStoreError> {
        let conn = self
            .connection
            .lock()
            .map_err(|_| TenancyStoreError::LockPoisoned)?;
        conn.query_row(
            "SELECT runtime_vm_id, created_at_unix FROM runtime_bindings
             WHERE instance_id = ?1 AND application_id = ?2 AND tenant_id = ?3",
            params![
                instance_id.to_string(),
                application_id.to_string(),
                tenant_id.to_string()
            ],
            |row| {
                Ok(RuntimeBinding {
                    application_id,
                    tenant_id,
                    instance_id,
                    runtime_vm_id: row.get(0)?,
                    created_at_unix: from_sql_u64(row.get::<_, i64>(1)?),
                })
            },
        )
        .optional()?
        .ok_or(TenancyStoreError::NotFound)
    }

    /// Returns every non-terminal logical instance with its runtime binding.
    /// Missing bindings are intentionally omitted for separate provisioning repair.
    pub fn list_bound_instances(
        &self,
    ) -> Result<Vec<(Instance, RuntimeBinding)>, TenancyStoreError> {
        let conn = self
            .connection
            .lock()
            .map_err(|_| TenancyStoreError::LockPoisoned)?;
        let mut statement = conn.prepare(
            "SELECT i.document, b.application_id, b.tenant_id, b.instance_id,
                    b.runtime_vm_id, b.created_at_unix
             FROM instances i
             INNER JOIN runtime_bindings b ON b.instance_id = i.id
             WHERE json_extract(i.document, '$.state') NOT IN ('deleted')
             ORDER BY i.rowid",
        )?;
        let rows = statement.query_map([], |row| {
            let document: String = row.get(0)?;
            let application_id: String = row.get(1)?;
            let tenant_id: String = row.get(2)?;
            let instance_id: String = row.get(3)?;
            let runtime_vm_id: String = row.get(4)?;
            let created_at_unix: u64 = from_sql_u64(row.get::<_, i64>(5)?);
            Ok((
                document,
                application_id,
                tenant_id,
                instance_id,
                runtime_vm_id,
                created_at_unix,
            ))
        })?;
        let mut result = Vec::new();
        for row in rows {
            let (document, application_id, tenant_id, instance_id, runtime_vm_id, created_at_unix) =
                row?;
            let instance: Instance = serde_json::from_str(&document)?;
            let binding = RuntimeBinding {
                application_id: ApplicationId(
                    uuid::Uuid::parse_str(&application_id)
                        .map_err(|error| TenancyStoreError::Validation(error.to_string()))?,
                ),
                tenant_id: TenantId(
                    uuid::Uuid::parse_str(&tenant_id)
                        .map_err(|error| TenancyStoreError::Validation(error.to_string()))?,
                ),
                instance_id: InstanceId(
                    uuid::Uuid::parse_str(&instance_id)
                        .map_err(|error| TenancyStoreError::Validation(error.to_string()))?,
                ),
                runtime_vm_id,
                created_at_unix,
            };
            result.push((instance, binding));
        }
        Ok(result)
    }

    /// Persist the cgroup identity under the active provisioning lease before
    /// QEMU is launched. A binding is immutable once written.
    #[allow(clippy::too_many_arguments)]
    pub fn bind_instance_cgroup(
        &self,
        operation_id: OperationId,
        worker_id: &str,
        instance_id: InstanceId,
        root_path: std::path::PathBuf,
        memory_max_bytes: u64,
        cpu_quota_micros: u64,
        cpu_period_micros: u64,
        pids_max: u64,
    ) -> Result<CgroupBinding, TenancyStoreError> {
        if worker_id.trim().is_empty()
            || worker_id.len() > 128
            || !root_path.is_absolute()
            || memory_max_bytes == 0
            || cpu_quota_micros == 0
            || cpu_period_micros == 0
            || pids_max == 0
            || cpu_quota_micros > cpu_period_micros.saturating_mul(1024)
        {
            return Err(TenancyStoreError::Validation(
                "invalid cgroup binding identity or limits".into(),
            ));
        }
        let root_path = root_path.canonicalize().map_err(|error| {
            TenancyStoreError::Validation(format!("invalid cgroup root: {error}"))
        })?;
        let root_path_text = root_path
            .to_str()
            .ok_or_else(|| {
                TenancyStoreError::Validation("cgroup root path must be valid UTF-8".into())
            })?
            .to_owned();
        let relative_path = instance_id.to_string();
        let mut conn = self
            .connection
            .lock()
            .map_err(|_| TenancyStoreError::LockPoisoned)?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let now = now_unix();
        let valid_claim: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM operations WHERE id = ?1 AND instance_id = ?2
             AND kind = 'provision_instance' AND status = 'running' AND lease_owner = ?3
             AND lease_expires_at_unix > ?4)",
            params![
                operation_id.to_string(),
                instance_id.to_string(),
                worker_id,
                to_sql_u64(now)
            ],
            |row| row.get(0),
        )?;
        if !valid_claim {
            return Err(TenancyStoreError::OperationClaimLost);
        }
        let binding = CgroupBinding {
            instance_id,
            root_path,
            relative_path,
            memory_max_bytes,
            cpu_quota_micros,
            cpu_period_micros,
            pids_max,
            created_at_unix: now,
        };
        let existing: Option<String> = tx
            .query_row(
                "SELECT document FROM instance_cgroup_bindings WHERE instance_id = ?1",
                [instance_id.to_string()],
                |row| row.get(0),
            )
            .optional()?;
        if let Some(document) = existing {
            let existing: CgroupBinding = serde_json::from_str(&document)?;
            if existing.root_path != binding.root_path
                || existing.relative_path != binding.relative_path
                || existing.memory_max_bytes != binding.memory_max_bytes
                || existing.cpu_quota_micros != binding.cpu_quota_micros
                || existing.cpu_period_micros != binding.cpu_period_micros
                || existing.pids_max != binding.pids_max
            {
                return Err(TenancyStoreError::CgroupBindingConflict);
            }
            tx.commit()?;
            return Ok(existing);
        }
        tx.execute(
            "INSERT INTO instance_cgroup_bindings (instance_id, root_path, relative_path, document)
             VALUES (?1, ?2, ?3, ?4)",
            params![
                instance_id.to_string(),
                root_path_text,
                binding.relative_path,
                serde_json::to_string(&binding)?
            ],
        )?;
        tx.commit()?;
        Ok(binding)
    }

    pub fn get_instance_cgroup(
        &self,
        instance_id: InstanceId,
    ) -> Result<CgroupBinding, TenancyStoreError> {
        let conn = self
            .connection
            .lock()
            .map_err(|_| TenancyStoreError::LockPoisoned)?;
        let document: Option<String> = conn
            .query_row(
                "SELECT document FROM instance_cgroup_bindings WHERE instance_id = ?1",
                [instance_id.to_string()],
                |row| row.get(0),
            )
            .optional()?;
        Ok(serde_json::from_str(
            &document.ok_or(TenancyStoreError::NotFound)?,
        )?)
    }

    /// Remove a cgroup binding only while the current provisioning worker
    /// still owns the operation lease. Callers must first prove the cgroup is
    /// absent or safely removed from the host; this method only updates metadata.
    pub fn remove_instance_cgroup_binding(
        &self,
        operation_id: OperationId,
        worker_id: &str,
        instance_id: InstanceId,
    ) -> Result<bool, TenancyStoreError> {
        if worker_id.trim().is_empty() || worker_id.len() > 128 {
            return Err(TenancyStoreError::InvalidOperationLease);
        }
        let mut conn = self
            .connection
            .lock()
            .map_err(|_| TenancyStoreError::LockPoisoned)?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let now = now_unix();
        let valid_claim: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM operations WHERE id = ?1 AND instance_id = ?2
             AND status = 'running' AND lease_owner = ?3 AND lease_expires_at_unix > ?4)",
            params![
                operation_id.to_string(),
                instance_id.to_string(),
                worker_id,
                to_sql_u64(now)
            ],
            |row| row.get(0),
        )?;
        if !valid_claim {
            return Err(TenancyStoreError::OperationClaimLost);
        }
        let changed = tx.execute(
            "DELETE FROM instance_cgroup_bindings WHERE instance_id = ?1",
            [instance_id.to_string()],
        )?;
        tx.commit()?;
        Ok(changed == 1)
    }

    pub fn list_instance_cgroups(&self) -> Result<Vec<CgroupBinding>, TenancyStoreError> {
        let conn = self
            .connection
            .lock()
            .map_err(|_| TenancyStoreError::LockPoisoned)?;
        let mut statement =
            conn.prepare("SELECT document FROM instance_cgroup_bindings ORDER BY instance_id")?;
        let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
        let mut bindings = Vec::new();
        for row in rows {
            bindings.push(serde_json::from_str(&row?)?);
        }
        Ok(bindings)
    }

    pub fn authorize_workload(
        &self,
        application_id: ApplicationId,
        tenant_id: TenantId,
        workload_id: WorkloadId,
    ) -> Result<WorkloadIdentity, TenancyStoreError> {
        let conn = self
            .connection
            .lock()
            .map_err(|_| TenancyStoreError::LockPoisoned)?;
        let tenant_enabled = conn
            .query_row(
                "SELECT a.enabled, t.document FROM applications a
             INNER JOIN tenants t ON t.application_id = a.id
             WHERE a.id = ?1 AND t.id = ?2",
                params![application_id.to_string(), tenant_id.to_string()],
                |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?)),
            )
            .optional()?;
        let (application_enabled, tenant_document) =
            tenant_enabled.ok_or(TenancyStoreError::TenantScopeMismatch)?;
        let tenant: Tenant = serde_json::from_str(&tenant_document)?;
        if application_enabled == 0 {
            return Err(TenancyStoreError::ApplicationDisabled);
        }
        if !tenant.enabled {
            return Err(TenancyStoreError::Disabled);
        }
        let document: Option<String> = conn
            .query_row(
                "SELECT document FROM workloads
             WHERE id = ?1 AND application_id = ?2 AND tenant_id = ?3",
                params![
                    workload_id.to_string(),
                    application_id.to_string(),
                    tenant_id.to_string()
                ],
                |row| row.get(0),
            )
            .optional()?;
        let workload: WorkloadIdentity =
            serde_json::from_str(&document.ok_or(TenancyStoreError::TenantScopeMismatch)?)?;
        workload
            .authorize_scope(application_id, tenant_id)
            .map_err(|_| TenancyStoreError::TenantScopeMismatch)?;
        Ok(workload)
    }
}

fn migrate(connection: &Connection) -> Result<(), TenancyStoreError> {
    let version: i64 = connection.pragma_query_value(None, "user_version", |row| row.get(0))?;
    if version > SCHEMA_VERSION {
        return Err(TenancyStoreError::UnsupportedSchema(version));
    }
    if version == 0 {
        let tx = connection.unchecked_transaction()?;
        tx.execute_batch(
            "CREATE TABLE applications (
                id TEXT PRIMARY KEY NOT NULL,
                external_key TEXT NOT NULL UNIQUE,
                enabled INTEGER NOT NULL DEFAULT 1 CHECK (enabled IN (0, 1)),
                document TEXT NOT NULL
             );
             CREATE TABLE tenants (
                id TEXT PRIMARY KEY NOT NULL,
                application_id TEXT NOT NULL REFERENCES applications(id),
                external_subject TEXT NOT NULL,
                document TEXT NOT NULL,
                UNIQUE(application_id, external_subject),
                UNIQUE(id, application_id)
             );
             CREATE TABLE instances (
                id TEXT PRIMARY KEY NOT NULL,
                application_id TEXT NOT NULL,
                tenant_id TEXT NOT NULL,
                provisioning_key TEXT NOT NULL,
                document TEXT NOT NULL,
                UNIQUE(application_id, tenant_id, provisioning_key),
                FOREIGN KEY(tenant_id, application_id) REFERENCES tenants(id, application_id)
             );
             CREATE TABLE workloads (
                id TEXT PRIMARY KEY NOT NULL,
                application_id TEXT NOT NULL,
                tenant_id TEXT NOT NULL,
                document TEXT NOT NULL,
                FOREIGN KEY(tenant_id, application_id) REFERENCES tenants(id, application_id)
             );
             PRAGMA user_version = 1;",
        )?;
        tx.commit()?;
    }
    if version < 2 {
        connection.execute_batch(
            "CREATE TABLE operations (
                id TEXT PRIMARY KEY NOT NULL,
                application_id TEXT NOT NULL,
                tenant_id TEXT NOT NULL,
                instance_id TEXT NOT NULL REFERENCES instances(id),
                status TEXT NOT NULL,
                document TEXT NOT NULL,
                FOREIGN KEY(tenant_id, application_id) REFERENCES tenants(id, application_id)
             );
             CREATE INDEX operations_instance_idx ON operations(instance_id);
             PRAGMA user_version = 2;",
        )?;
    }
    if version < 3 {
        connection.execute_batch(
            "CREATE TABLE runtime_bindings (
                instance_id TEXT PRIMARY KEY NOT NULL REFERENCES instances(id),
                application_id TEXT NOT NULL,
                tenant_id TEXT NOT NULL,
                runtime_vm_id TEXT NOT NULL UNIQUE,
                created_at_unix INTEGER NOT NULL,
                FOREIGN KEY(tenant_id, application_id) REFERENCES tenants(id, application_id)
             );
             CREATE INDEX runtime_bindings_scope_idx
             ON runtime_bindings(application_id, tenant_id, instance_id);
             PRAGMA user_version = 3;",
        )?;
    }
    if version < 4 {
        connection.execute_batch(
            "CREATE TABLE application_credentials (
                key_digest TEXT PRIMARY KEY NOT NULL,
                application_id TEXT NOT NULL REFERENCES applications(id),
                created_at_unix INTEGER NOT NULL
             );
             CREATE INDEX application_credentials_app_idx ON application_credentials(application_id);
             PRAGMA user_version = 4;"
        )?;
    }
    if version < 5 {
        connection.execute_batch("CREATE INDEX tenants_application_subject_idx ON tenants(application_id, external_subject); PRAGMA user_version = 5;")?;
    }

    if version < 6 {
        // Applying these statements one by one keeps a half-migrated database
        // recoverable: a database that already has some of the columns still
        // reaches version 6 instead of failing on a duplicate column.
        let tx = connection.unchecked_transaction()?;
        let existing: Vec<String> = {
            let mut stmt = tx.prepare("PRAGMA table_info(operations)")?;
            let names = stmt.query_map([], |row| row.get::<_, String>(1))?;
            names.collect::<Result<Vec<_>, _>>()?
        };
        for (column, ddl) in [
            (
                "lease_owner",
                "ALTER TABLE operations ADD COLUMN lease_owner TEXT",
            ),
            (
                "lease_expires_at_unix",
                "ALTER TABLE operations ADD COLUMN lease_expires_at_unix INTEGER NOT NULL DEFAULT 0",
            ),
            (
                "attempt_count",
                "ALTER TABLE operations ADD COLUMN attempt_count INTEGER NOT NULL DEFAULT 0",
            ),
            (
                "created_at_unix",
                "ALTER TABLE operations ADD COLUMN created_at_unix INTEGER NOT NULL DEFAULT 0",
            ),
            (
                "kind",
                "ALTER TABLE operations ADD COLUMN kind TEXT NOT NULL DEFAULT ''",
            ),
        ] {
            if !existing.iter().any(|name| name == column) {
                tx.execute_batch(ddl)?;
            }
        }
        tx.execute_batch(
            "CREATE INDEX IF NOT EXISTS operations_claim_idx
                 ON operations(status, lease_expires_at_unix, created_at_unix);
                 PRAGMA user_version = 6;",
        )?;
        tx.commit()?;
    }

    if version < 7 {
        connection.execute_batch("CREATE TABLE image_catalog (reference TEXT PRIMARY KEY NOT NULL, enabled INTEGER NOT NULL CHECK (enabled IN (0, 1)), document TEXT NOT NULL); PRAGMA user_version = 7;")?;
    }

    if version < 8 {
        connection.execute_batch("CREATE TABLE disk_allocations (instance_id TEXT PRIMARY KEY NOT NULL REFERENCES instances(id), status TEXT NOT NULL CHECK (status IN ('reserved', 'creating', 'allocated', 'failed')), document TEXT NOT NULL, created_at_unix INTEGER NOT NULL DEFAULT 0); CREATE INDEX disk_allocations_status_idx ON disk_allocations(status); CREATE UNIQUE INDEX disk_allocations_overlay_path_idx ON disk_allocations(json_extract(document, '$.overlay_path')); PRAGMA user_version = 8;")?;
    }

    if version < 9 {
        connection.execute_batch(
            "BEGIN IMMEDIATE;
             CREATE TABLE instance_capacity_reservations (
                instance_id TEXT PRIMARY KEY NOT NULL REFERENCES instances(id),
                vcpus INTEGER NOT NULL CHECK (vcpus > 0),
                memory_mib INTEGER NOT NULL CHECK (memory_mib > 0),
                disk_bytes INTEGER NOT NULL CHECK (disk_bytes > 0),
                compute_active INTEGER NOT NULL CHECK (compute_active IN (0, 1)),
                disk_active INTEGER NOT NULL CHECK (disk_active IN (0, 1))
             );
             CREATE INDEX capacity_compute_active_idx ON instance_capacity_reservations(compute_active);
             CREATE INDEX capacity_disk_active_idx ON instance_capacity_reservations(disk_active);
             INSERT INTO instance_capacity_reservations
             (instance_id, vcpus, memory_mib, disk_bytes, compute_active, disk_active)
             SELECT i.id,
                    CAST(json_extract(i.document, '$.spec.resources.vcpus') AS INTEGER),
                    CAST(json_extract(i.document, '$.spec.resources.memory_mib') AS INTEGER),
                    CAST(json_extract(i.document, '$.spec.resources.disk_capacity_bytes') AS INTEGER),
                    CASE WHEN json_extract(i.document, '$.state') IN
                         ('starting', 'ready', 'busy', 'stopping', 'recovering') THEN 1 ELSE 0 END,
                    CASE WHEN EXISTS (
                        SELECT 1 FROM disk_allocations d WHERE d.instance_id = i.id
                        AND d.status IN ('reserved', 'creating', 'allocated')
                    ) THEN 1 ELSE 0 END
             FROM instances i
             WHERE CAST(json_extract(i.document, '$.spec.resources.vcpus') AS INTEGER) > 0
               AND CAST(json_extract(i.document, '$.spec.resources.memory_mib') AS INTEGER) > 0
               AND CAST(json_extract(i.document, '$.spec.resources.disk_capacity_bytes') AS INTEGER) > 0;
                 PRAGMA user_version = 9;
                 COMMIT;"
            )?;
    }

    if version < 10 {
        // disk_allocations is read back in reservation order, so the
        // timestamp it orders by has to exist as a real column.
        let tx = connection.unchecked_transaction()?;
        let has_column: bool = {
            let mut stmt = tx.prepare("PRAGMA table_info(disk_allocations)")?;
            let names = stmt.query_map([], |row| row.get::<_, String>(1))?;
            names
                .collect::<Result<Vec<_>, _>>()?
                .iter()
                .any(|name| name == "created_at_unix")
        };
        if !has_column {
            tx.execute_batch(
                    "ALTER TABLE disk_allocations ADD COLUMN created_at_unix INTEGER NOT NULL DEFAULT 0"
                )?;
        }
        tx.execute_batch("PRAGMA user_version = 10;")?;
        tx.commit()?;
    }

    if version < 11 {
        connection.execute_batch(
            "BEGIN IMMEDIATE;
             CREATE TABLE instance_cgroup_bindings (
                instance_id TEXT PRIMARY KEY NOT NULL REFERENCES instances(id),
                root_path TEXT NOT NULL,
                relative_path TEXT NOT NULL,
                document TEXT NOT NULL
             );
             CREATE INDEX instance_cgroup_root_idx ON instance_cgroup_bindings(root_path);
             PRAGMA user_version = 11;
             COMMIT;",
        )?;
    }

    if version < 12 {
        let tx = connection.unchecked_transaction()?;
        let would_overflow: bool = tx.query_row(
            "SELECT EXISTS(
                SELECT 1 FROM instance_capacity_reservations
                WHERE compute_active = 1 AND memory_mib > ?1
             )",
            [i64::MAX - 256],
            |row| row.get(0),
        )?;
        if would_overflow {
            return Err(TenancyStoreError::Validation(
                "schema v12 memory overhead migration would overflow a stored capacity reservation"
                    .into(),
            ));
        }
        tx.execute(
            "UPDATE instance_capacity_reservations
             SET memory_mib = memory_mib + 256
             WHERE compute_active = 1",
            [],
        )?;
        tx.pragma_update(None, "user_version", 12)?;
        tx.commit()?;
    }

    if version < 13 {
        connection.execute_batch(
                "CREATE TABLE workspace_volumes (
                    id TEXT PRIMARY KEY NOT NULL,
                    application_id TEXT NOT NULL,
                    tenant_id TEXT NOT NULL,
                    idempotency_key TEXT NOT NULL,
                    status TEXT NOT NULL CHECK (status IN ('reserved', 'creating', 'ready', 'attached', 'failed')),
                    attached_instance TEXT,
                    document TEXT NOT NULL,
                    created_at_unix INTEGER NOT NULL DEFAULT 0,
                    updated_at_unix INTEGER NOT NULL DEFAULT 0,
                    UNIQUE(application_id, tenant_id, idempotency_key),
                    UNIQUE(attached_instance),
                    FOREIGN KEY(tenant_id, application_id) REFERENCES tenants(id, application_id)
                 );
                 CREATE INDEX workspace_volumes_tenant_idx ON workspace_volumes(application_id, tenant_id);
                 CREATE UNIQUE INDEX workspace_volumes_disk_path_idx ON workspace_volumes(json_extract(document, '$.disk_path'));
                 PRAGMA user_version = 13;",
            )?;
    }

    Ok(())
}

pub fn sha256_file(path: &Path) -> Result<String, TenancyStoreError> {
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 1024 * 1024];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect())
}

fn credential_digest(api_key: &str) -> String {
    let digest = Sha256::digest(api_key.as_bytes());
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn valid_instance_transition(from: InstanceState, to: InstanceState) -> bool {
    matches!(
        (from, to),
        (
            InstanceState::Provisioning,
            InstanceState::Starting | InstanceState::Failed | InstanceState::Deleting
        ) | (
            InstanceState::Starting,
            InstanceState::Ready
                | InstanceState::Failed
                | InstanceState::Recovering
                | InstanceState::Stopping
        ) | (
            InstanceState::Ready,
            InstanceState::Busy
                | InstanceState::Stopping
                | InstanceState::Failed
                | InstanceState::Recovering
                | InstanceState::Deleting
        ) | (
            InstanceState::Busy,
            InstanceState::Ready
                | InstanceState::Stopping
                | InstanceState::Failed
                | InstanceState::Recovering
        ) | (
            InstanceState::Stopping,
            InstanceState::Stopped | InstanceState::Failed | InstanceState::Recovering
        ) | (
            InstanceState::Stopped,
            InstanceState::Starting | InstanceState::Deleting
        ) | (
            InstanceState::Recovering,
            InstanceState::Ready | InstanceState::Failed | InstanceState::Stopping
        ) | (
            InstanceState::Failed,
            InstanceState::Recovering | InstanceState::Deleting
        ) | (
            InstanceState::Deleting,
            InstanceState::Deleted | InstanceState::Failed
        )
    )
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// SQLite stores integers as i64; rusqlite does not map u64. These convert at the
/// database boundary so domain types can stay unsigned.
fn to_sql_u64(value: u64) -> i64 {
    value as i64
}

fn from_sql_u64(value: i64) -> u64 {
    value as u64
}

#[cfg(test)]
mod tests {
    use super::*;
    use vm_core::{ResourceProfile, WorkloadKind};

    fn setup() -> (TenancyStore, Application, Tenant) {
        let store = TenancyStore::open_in_memory().unwrap();
        let app = Application {
            id: ApplicationId::new(),
            name: "integration".into(),
            external_key: "integration-key".into(),
            enabled: true,
        };
        store.register_application(app.clone()).unwrap();
        let tenant = Tenant {
            id: TenantId::new(),
            application_id: app.id,
            external_subject: "account-1".into(),
            enabled: true,
        };
        store.register_tenant(tenant.clone()).unwrap();
        (store, app, tenant)
    }

    fn spec() -> InstanceSpec {
        InstanceSpec {
            profile: "small".into(),
            resources: ResourceProfile {
                vcpus: 2,
                memory_mib: 2048,
                disk_capacity_bytes: 10_000,
            },
            guest_os: "linux".into(),
            image_reference: "linux-stable".into(),
            ssh_authorized_keys: Vec::new(),
            volume_id: None,
        }
    }

    #[test]
    fn managed_image_catalog_resolves_only_digest_verified_immutable_references() {
        let (store, _, _) = setup();
        let path =
            std::env::temp_dir().join(format!("vectolith-image-{}.qcow2", uuid::Uuid::new_v4()));
        std::fs::write(&path, b"test image bytes").unwrap();
        let digest = sha256_file(&path).unwrap();
        let image = ManagedImage {
            reference: "linux:stable-x86_64".into(),
            guest_os: "linux".into(),
            format: "qcow2".into(),
            sha256: digest,
            backing_path: path.clone(),
            virtual_size_bytes: 1024 * 1024 * 1024,
            enabled: true,
        };
        let registered = store.register_managed_image(image).unwrap();
        assert!(registered.backing_path.is_absolute());
        assert_eq!(
            store.resolve_managed_image("linux:stable-x86_64").unwrap(),
            registered
        );
        let request = InstanceSpec {
            profile: "small".into(),
            resources: ResourceProfile {
                vcpus: 2,
                memory_mib: 2048,
                disk_capacity_bytes: 2 * 1024 * 1024 * 1024,
            },
            guest_os: "linux".into(),
            image_reference: "linux:stable-x86_64".into(),
            ssh_authorized_keys: Vec::new(),
            volume_id: None,
        };
        assert_eq!(
            store.resolve_image_for_instance(&request).unwrap(),
            registered
        );
        let mut undersized = request.clone();
        undersized.resources.disk_capacity_bytes = registered.virtual_size_bytes - 1;
        assert!(matches!(
            store.resolve_image_for_instance(&undersized),
            Err(TenancyStoreError::Validation(_))
        ));
        assert_eq!(store.list_managed_images().unwrap(), vec![registered]);
        assert!(matches!(
            store.register_managed_image(ManagedImage {
                reference: "linux:stable-x86_64".into(),
                ..store.resolve_managed_image("linux:stable-x86_64").unwrap()
            }),
            Err(TenancyStoreError::Database(_))
        ));
        std::fs::write(&path, b"tampered image bytes").unwrap();
        assert!(matches!(
            store.resolve_managed_image("linux:stable-x86_64"),
            Err(TenancyStoreError::ImageDigestMismatch)
        ));
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn disk_allocation_reservation_is_durable_unique_and_recoverable() {
        let (store, app, tenant) = setup();
        let mut request = spec();
        request.resources.disk_capacity_bytes = 10_000;
        let instance = store
            .create_instance(app.id, tenant.id, "disk-request", request.clone())
            .unwrap();
        let image_path = std::env::temp_dir().join(format!(
            "vectolith-disk-base-{}.qcow2",
            uuid::Uuid::new_v4()
        ));
        std::fs::write(&image_path, b"base image").unwrap();
        let image = ManagedImage {
            reference: request.image_reference.clone(),
            guest_os: request.guest_os.clone(),
            format: "qcow2".into(),
            sha256: sha256_file(&image_path).unwrap(),
            backing_path: image_path.clone(),
            virtual_size_bytes: 5_000,
            enabled: true,
        };
        let image = store.register_managed_image(image).unwrap();
        let overlay =
            std::env::temp_dir().join(format!("vectolith-overlay-{}.qcow2", uuid::Uuid::new_v4()));
        let claim = store
            .claim_next_operation("disk-worker", 60)
            .unwrap()
            .unwrap();
        let reserved = store
            .reserve_disk_allocation(
                claim.operation.id,
                "disk-worker",
                instance.id,
                &image.reference,
                overlay.clone(),
                10_000,
            )
            .unwrap();
        assert_eq!(reserved.status, DiskAllocationStatus::Reserved);
        assert_eq!(
            store.list_incomplete_disk_allocations().unwrap(),
            vec![reserved.clone()]
        );
        assert!(matches!(
            store.reserve_disk_allocation(
                claim.operation.id,
                "disk-worker",
                instance.id,
                &image.reference,
                overlay.clone(),
                10_000
            ),
            Err(TenancyStoreError::DiskAllocationExists)
        ));
        let creating = store
            .transition_disk_allocation(
                claim.operation.id,
                "disk-worker",
                instance.id,
                DiskAllocationStatus::Creating,
            )
            .unwrap();
        assert_eq!(creating.status, DiskAllocationStatus::Creating);
        let allocated = store
            .transition_disk_allocation(
                claim.operation.id,
                "disk-worker",
                instance.id,
                DiskAllocationStatus::Allocated,
            )
            .unwrap();
        assert_eq!(allocated.status, DiskAllocationStatus::Allocated);
        assert!(store.list_incomplete_disk_allocations().unwrap().is_empty());
        assert!(matches!(
            store.transition_disk_allocation(
                claim.operation.id,
                "disk-worker",
                instance.id,
                DiskAllocationStatus::Failed
            ),
            Err(TenancyStoreError::InvalidDiskAllocationTransition)
        ));
        assert_eq!(store.get_disk_allocation(instance.id).unwrap(), allocated);
        std::fs::remove_file(image_path).unwrap();
    }

    #[test]
    fn disk_allocation_mutations_reject_non_owner_and_expired_claims() {
        let (store, app, tenant) = setup();
        let instance = store
            .create_instance(app.id, tenant.id, "disk-lease", spec())
            .unwrap();
        let image_path = std::env::temp_dir().join(format!(
            "vectolith-disk-lease-{}.qcow2",
            uuid::Uuid::new_v4()
        ));
        std::fs::write(&image_path, b"lease test image").unwrap();
        let image = ManagedImage {
            reference: "linux-stable".into(),
            guest_os: "linux".into(),
            format: "qcow2".into(),
            sha256: sha256_file(&image_path).unwrap(),
            backing_path: image_path.clone(),
            virtual_size_bytes: 5_000,
            enabled: true,
        };
        store.register_managed_image(image).unwrap();
        let claim = store
            .claim_next_operation("lease-owner", 60)
            .unwrap()
            .unwrap();
        let overlay = std::env::temp_dir().join(format!(
            "vectolith-disk-lease-{}.qcow2",
            uuid::Uuid::new_v4()
        ));
        assert!(matches!(
            store.reserve_disk_allocation(
                claim.operation.id,
                "intruder",
                instance.id,
                "linux-stable",
                overlay.clone(),
                10_000
            ),
            Err(TenancyStoreError::OperationClaimLost)
        ));
        {
            let conn = store.connection.lock().unwrap();
            conn.execute(
                "UPDATE operations SET lease_expires_at_unix = 0 WHERE id = ?1",
                [claim.operation.id.to_string()],
            )
            .unwrap();
        }
        assert!(matches!(
            store.reserve_disk_allocation(
                claim.operation.id,
                "lease-owner",
                instance.id,
                "linux-stable",
                overlay,
                10_000
            ),
            Err(TenancyStoreError::OperationClaimLost)
        ));
        std::fs::remove_file(image_path).unwrap();
    }

    #[test]
    fn aggregate_host_capacity_reservations_are_atomic_and_idempotent() {
        let (store, app, tenant) = setup();
        let first = store
            .create_instance(app.id, tenant.id, "capacity-a", spec())
            .unwrap();
        let second = store
            .create_instance(app.id, tenant.id, "capacity-b", spec())
            .unwrap();
        let limits = HostCapacityLimits {
            vcpus: 2,
            memory_mib: 2048,
            disk_bytes: 20_000,
        };
        let reservation = store
            .reserve_instance_capacity(first.id, 2, 2048, 10_000, limits)
            .unwrap();
        assert!(reservation.compute_active && reservation.disk_active);
        assert_eq!(
            store
                .reserve_instance_capacity(first.id, 2, 2048, 10_000, limits)
                .unwrap(),
            reservation
        );
        assert!(matches!(
            store.reserve_instance_capacity(second.id, 1, 1024, 10_000, limits),
            Err(TenancyStoreError::CapacityExceeded)
        ));
        assert!(matches!(
            store.reserve_instance_capacity(first.id, 1, 1024, 10_000, limits),
            Err(TenancyStoreError::CapacityReservationConflict)
        ));
        assert!(store.release_compute_capacity(first.id).unwrap());
        let second_reservation = store
            .reserve_instance_capacity(second.id, 2, 2048, 10_000, limits)
            .unwrap();
        assert!(second_reservation.compute_active);
        assert!(store.release_disk_capacity(first.id).unwrap());
        assert!(!store.release_disk_capacity(first.id).unwrap());
    }

    #[test]
    fn capacity_release_requires_current_operation_lease() {
        let (store, app, tenant) = setup();
        let instance = store
            .create_instance(app.id, tenant.id, "capacity-lease", spec())
            .unwrap();
        store
            .reserve_instance_capacity(
                instance.id,
                2,
                2048,
                10_000,
                HostCapacityLimits {
                    vcpus: 4,
                    memory_mib: 4096,
                    disk_bytes: 20_000,
                },
            )
            .unwrap();
        let claim = store
            .claim_next_operation("capacity-owner", 60)
            .unwrap()
            .unwrap();

        assert!(matches!(
            store.release_compute_capacity_claim(claim.operation.id, "intruder", instance.id),
            Err(TenancyStoreError::OperationClaimLost)
        ));
        assert!(matches!(
            store.release_disk_capacity_claim(claim.operation.id, "intruder", instance.id),
            Err(TenancyStoreError::OperationClaimLost)
        ));

        {
            let conn = store.connection.lock().unwrap();
            conn.execute(
                "UPDATE operations SET lease_expires_at_unix = 0 WHERE id = ?1",
                [claim.operation.id.to_string()],
            )
            .unwrap();
        }
        assert!(matches!(
            store.release_compute_capacity_claim(claim.operation.id, "capacity-owner", instance.id),
            Err(TenancyStoreError::OperationClaimLost)
        ));
        assert!(matches!(
            store.release_disk_capacity_claim(claim.operation.id, "capacity-owner", instance.id),
            Err(TenancyStoreError::OperationClaimLost)
        ));

        let conn = store.connection.lock().unwrap();
        let (compute_active, disk_active): (bool, bool) = conn.query_row(
            "SELECT compute_active, disk_active FROM instance_capacity_reservations WHERE instance_id = ?1",
            [instance.id.to_string()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        ).unwrap();
        assert!(compute_active && disk_active);
    }

    #[test]
    fn persists_tenant_scoped_instances_and_idempotency() {
        let (store, app, tenant) = setup();
        let first = store
            .create_instance(app.id, tenant.id, "request-1", spec())
            .unwrap();
        let repeated = store
            .create_instance(app.id, tenant.id, "request-1", spec())
            .unwrap();
        assert_eq!(first.id, repeated.id);
        let conn = store.connection.lock().unwrap();
        let operation_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM operations", [], |row| row.get(0))
            .unwrap();
        assert_eq!(operation_count, 1);
        drop(conn);
        assert_eq!(
            store.get_instance(app.id, tenant.id, first.id).unwrap(),
            first
        );
        assert!(matches!(
            store.create_instance(
                app.id,
                tenant.id,
                "request-1",
                InstanceSpec {
                    profile: "large".into(),
                    ..spec()
                }
            ),
            Err(TenancyStoreError::IdempotencyConflict)
        ));
        assert!(matches!(
            store.get_instance(ApplicationId::new(), tenant.id, first.id),
            Err(TenancyStoreError::NotFound)
        ));
    }

    #[test]
    fn lifecycle_updates_are_validated_and_operations_are_durable() {
        let (store, app, tenant) = setup();
        let instance = store
            .create_instance(app.id, tenant.id, "lifecycle-1", spec())
            .unwrap();
        let stmt = store.connection.lock().unwrap();
        let operation_id: String = stmt
            .query_row("SELECT id FROM operations LIMIT 1", [], |row| row.get(0))
            .unwrap();
        drop(stmt);
        let op_id = OperationId(uuid::Uuid::parse_str(&operation_id).unwrap());
        let op = store.get_operation(app.id, tenant.id, op_id).unwrap();
        assert_eq!(op.status, OperationStatus::Accepted);
        store
            .transition_instance(
                app.id,
                tenant.id,
                instance.id,
                InstanceState::Starting,
                None,
            )
            .unwrap();
        store
            .reserve_instance_capacity(
                instance.id,
                2,
                2048,
                10_000,
                HostCapacityLimits {
                    vcpus: 4,
                    memory_mib: 4096,
                    disk_bytes: 20_000,
                },
            )
            .unwrap();
        store
            .bind_runtime(app.id, tenant.id, instance.id, &instance.id.to_string())
            .unwrap();
        let running = store
            .transition_instance(app.id, tenant.id, instance.id, InstanceState::Ready, None)
            .unwrap();
        assert_eq!(running.state, InstanceState::Ready);
        assert_eq!(
            store
                .get_operation(app.id, tenant.id, op_id)
                .unwrap()
                .status,
            OperationStatus::Succeeded
        );
        assert!(matches!(
            store.transition_instance(
                app.id,
                tenant.id,
                instance.id,
                InstanceState::Provisioning,
                None
            ),
            Err(TenancyStoreError::InvalidInstanceTransition)
        ));
    }

    #[test]
    fn application_api_keys_are_hashed_and_scoped_to_enabled_applications() {
        let (store, app, _) = setup();
        let secret = "vct_test_key_0123456789abcdef0123456789abcdef";
        store.register_api_key(app.id, secret).unwrap();
        assert_eq!(store.authenticate_application(secret).unwrap(), app.id);
        assert!(matches!(
            store.authenticate_application("unknown_credential_0123456789abcdef"),
            Err(TenancyStoreError::InvalidCredential)
        ));
        let conn = store.connection.lock().unwrap();
        let stored: String = conn
            .query_row(
                "SELECT key_digest FROM application_credentials LIMIT 1",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_ne!(stored, secret);
        assert_eq!(stored.len(), 64);
    }
    #[test]
    fn tenant_lookup_and_credential_revocation_are_application_scoped() {
        let (store, app, tenant) = setup();
        let other_app = Application {
            id: ApplicationId::new(),
            name: "other".into(),
            external_key: "other-app".into(),
            enabled: true,
        };
        store.register_application(other_app.clone()).unwrap();
        let secret = "vct_test_key_revocation_0123456789abcdef0123456789";
        store.register_api_key(app.id, secret).unwrap();
        assert_eq!(
            store
                .get_tenant_by_external_subject(app.id, "account-1")
                .unwrap(),
            tenant
        );
        assert!(matches!(
            store.get_tenant_by_external_subject(other_app.id, "account-1"),
            Err(TenancyStoreError::NotFound)
        ));
        assert!(store.revoke_api_key(app.id, secret).unwrap());
        assert!(!store.revoke_api_key(app.id, secret).unwrap());
        assert!(matches!(
            store.authenticate_application(secret),
            Err(TenancyStoreError::InvalidCredential)
        ));
    }

    #[test]
    fn operation_claims_are_exclusive_and_expired_leases_can_be_reclaimed() {
        let (store, app, tenant) = setup();
        let instance = store
            .create_instance(app.id, tenant.id, "claim-1", spec())
            .unwrap();
        let first = store.claim_next_operation("worker-a", 60).unwrap().unwrap();
        assert_eq!(first.operation.instance_id, instance.id);
        assert_eq!(first.attempt, 1);
        assert!(
            store
                .validate_operation_claim(first.operation.id, "worker-a", instance.id)
                .is_ok()
        );
        assert!(matches!(
            store.validate_operation_claim(first.operation.id, "worker-b", instance.id),
            Err(TenancyStoreError::OperationClaimLost)
        ));
        assert!(
            store
                .claim_next_operation("worker-b", 60)
                .unwrap()
                .is_none()
        );
        assert!(
            !store
                .release_operation_claim(first.operation.id, "worker-b")
                .unwrap()
        );
        assert!(
            store
                .release_operation_claim(first.operation.id, "worker-a")
                .unwrap()
        );
        let second = store.claim_next_operation("worker-b", 60).unwrap().unwrap();
        assert_eq!(second.operation.id, first.operation.id);
        assert_eq!(second.attempt, 2);
        assert_eq!(second.lease_owner, "worker-b");
    }

    #[test]
    fn operation_completion_atomically_updates_instance_and_releases_claim() {
        let (store, app, tenant) = setup();
        let instance = store
            .create_instance(app.id, tenant.id, "complete-operation", spec())
            .unwrap();
        let claim = store.claim_next_operation("worker-a", 60).unwrap().unwrap();
        store
            .reserve_instance_capacity(
                instance.id,
                2,
                2048,
                10_000,
                HostCapacityLimits {
                    vcpus: 4,
                    memory_mib: 4096,
                    disk_bytes: 20_000,
                },
            )
            .unwrap();
        store
            .transition_instance_claim(claim.operation.id, "worker-a", InstanceState::Starting)
            .unwrap();
        let ready = store
            .complete_provisioning_claim(claim.operation.id, "worker-a", "runtime-complete-001")
            .unwrap();
        assert_eq!(ready.id, instance.id);
        assert_eq!(ready.state, InstanceState::Ready);
        let operation = store
            .get_operation(app.id, tenant.id, claim.operation.id)
            .unwrap();
        assert_eq!(operation.status, OperationStatus::Succeeded);
        assert!(
            store
                .claim_next_operation("worker-b", 60)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn provisioning_completion_atomically_binds_runtime_and_marks_ready() {
        let (store, app, tenant) = setup();
        let instance = store
            .create_instance(app.id, tenant.id, "atomic-runtime-completion", spec())
            .unwrap();
        let claim = store.claim_next_operation("worker-a", 60).unwrap().unwrap();
        store
            .reserve_instance_capacity(
                instance.id,
                2,
                2048,
                10_000,
                HostCapacityLimits {
                    vcpus: 4,
                    memory_mib: 4096,
                    disk_bytes: 20_000,
                },
            )
            .unwrap();
        store
            .transition_instance_claim(claim.operation.id, "worker-a", InstanceState::Starting)
            .unwrap();
        let ready = store
            .complete_provisioning_claim(claim.operation.id, "worker-a", "runtime-atomic-001")
            .unwrap();
        assert_eq!(ready.state, InstanceState::Ready);
        let binding = store
            .get_runtime_binding(app.id, tenant.id, instance.id)
            .unwrap();
        assert_eq!(binding.runtime_vm_id, "runtime-atomic-001");
        assert_eq!(
            store
                .get_operation(app.id, tenant.id, claim.operation.id)
                .unwrap()
                .status,
            OperationStatus::Succeeded
        );
    }

    #[test]
    fn expired_claim_cannot_commit_runtime_binding() {
        let (store, app, tenant) = setup();
        let instance = store
            .create_instance(app.id, tenant.id, "expired-runtime-completion", spec())
            .unwrap();
        let claim = store.claim_next_operation("worker-a", 60).unwrap().unwrap();
        store
            .reserve_instance_capacity(
                instance.id,
                2,
                2048,
                10_000,
                HostCapacityLimits {
                    vcpus: 4,
                    memory_mib: 4096,
                    disk_bytes: 20_000,
                },
            )
            .unwrap();
        store
            .transition_instance_claim(claim.operation.id, "worker-a", InstanceState::Starting)
            .unwrap();
        {
            let conn = store.connection.lock().unwrap();
            conn.execute(
                "UPDATE operations SET lease_expires_at_unix = 0 WHERE id = ?1",
                [claim.operation.id.to_string()],
            )
            .unwrap();
        }
        assert!(matches!(
            store.complete_provisioning_claim(
                claim.operation.id,
                "worker-a",
                "runtime-expired-001"
            ),
            Err(TenancyStoreError::OperationClaimLost)
        ));
        assert_eq!(
            store
                .get_instance(app.id, tenant.id, instance.id)
                .unwrap()
                .state,
            InstanceState::Starting
        );
        assert!(matches!(
            store.get_runtime_binding(app.id, tenant.id, instance.id),
            Err(TenancyStoreError::NotFound)
        ));
    }

    #[test]
    fn expired_operation_claim_cannot_complete_instance() {
        let (store, app, tenant) = setup();
        let instance = store
            .create_instance(app.id, tenant.id, "expired-completion", spec())
            .unwrap();
        let claim = store.claim_next_operation("worker-a", 60).unwrap().unwrap();
        {
            let conn = store.connection.lock().unwrap();
            conn.execute(
                "UPDATE operations SET lease_expires_at_unix = 0 WHERE id = ?1",
                [claim.operation.id.to_string()],
            )
            .unwrap();
        }
        assert!(matches!(
            store.complete_operation_claim(
                claim.operation.id,
                "worker-a",
                InstanceState::Failed,
                Some("expired".into())
            ),
            Err(TenancyStoreError::OperationClaimLost)
        ));
        assert_eq!(
            store
                .get_instance(app.id, tenant.id, instance.id)
                .unwrap()
                .state,
            InstanceState::Provisioning
        );
    }

    #[test]
    fn expired_operation_claim_cannot_be_released_by_stale_owner() {
        let (store, app, tenant) = setup();
        let instance = store
            .create_instance(app.id, tenant.id, "expired-release", spec())
            .unwrap();
        let claim = store.claim_next_operation("worker-a", 60).unwrap().unwrap();
        assert_eq!(claim.operation.instance_id, instance.id);
        {
            let conn = store.connection.lock().unwrap();
            conn.execute(
                "UPDATE operations SET lease_expires_at_unix = 0 WHERE id = ?1",
                [claim.operation.id.to_string()],
            )
            .unwrap();
        }
        assert!(
            !store
                .release_operation_claim(claim.operation.id, "worker-a")
                .unwrap()
        );
        let reclaimed = store.claim_next_operation("worker-b", 60).unwrap().unwrap();
        assert_eq!(reclaimed.operation.id, claim.operation.id);
        assert_eq!(reclaimed.attempt, 2);
    }

    #[test]
    fn operation_lease_renewal_requires_current_unexpired_owner() {
        let (store, app, tenant) = setup();
        let instance = store
            .create_instance(app.id, tenant.id, "renew-1", spec())
            .unwrap();
        let claim = store.claim_next_operation("worker-a", 60).unwrap().unwrap();
        assert_eq!(claim.operation.instance_id, instance.id);
        assert!(matches!(
            store.renew_operation_claim(claim.operation.id, "worker-b", 60),
            Err(TenancyStoreError::OperationClaimLost)
        ));
        let expiry = store
            .renew_operation_claim(claim.operation.id, "worker-a", 120)
            .unwrap();
        assert!(expiry >= claim.lease_expires_at_unix);
    }

    #[test]
    fn operation_claim_rejects_invalid_lease_parameters() {
        let (store, _, _) = setup();
        assert!(matches!(
            store.claim_next_operation("", 10),
            Err(TenancyStoreError::InvalidOperationLease)
        ));
        assert!(matches!(
            store.claim_next_operation("worker", 0),
            Err(TenancyStoreError::InvalidOperationLease)
        ));
    }

    #[test]
    fn runtime_binding_is_durable_scoped_and_idempotent() {
        let (store, app, tenant) = setup();
        let instance = store
            .create_instance(app.id, tenant.id, "binding-1", spec())
            .unwrap();
        let binding = store
            .bind_runtime(app.id, tenant.id, instance.id, "runtime-vm-001")
            .unwrap();
        assert_eq!(
            store
                .bind_runtime(app.id, tenant.id, instance.id, "runtime-vm-001")
                .unwrap(),
            binding
        );
        assert_eq!(
            store
                .get_runtime_binding(app.id, tenant.id, instance.id)
                .unwrap(),
            binding
        );
        let bound = store.list_bound_instances().unwrap();
        assert_eq!(bound.len(), 1);
        assert_eq!(bound[0].0.id, instance.id);
        assert_eq!(bound[0].1.runtime_vm_id, "runtime-vm-001");
        assert!(matches!(
            store.bind_runtime(app.id, tenant.id, instance.id, "runtime-vm-002"),
            Err(TenancyStoreError::RuntimeBindingConflict)
        ));
        assert!(matches!(
            store.get_runtime_binding(ApplicationId::new(), tenant.id, instance.id),
            Err(TenancyStoreError::NotFound)
        ));
    }

    #[test]
    fn runtime_vm_cannot_be_bound_to_two_instances() {
        let (store, app, tenant) = setup();
        let first = store
            .create_instance(app.id, tenant.id, "binding-a", spec())
            .unwrap();
        let second = store
            .create_instance(app.id, tenant.id, "binding-b", spec())
            .unwrap();
        store
            .bind_runtime(app.id, tenant.id, first.id, "runtime-shared")
            .unwrap();
        assert!(matches!(
            store.bind_runtime(app.id, tenant.id, second.id, "runtime-shared"),
            Err(TenancyStoreError::RuntimeAlreadyBound)
        ));
    }

    #[test]
    fn cgroup_bindings_are_durable_and_require_the_current_provisioning_lease() {
        let (store, app, tenant) = setup();
        let instance = store
            .create_instance(app.id, tenant.id, "cgroup-binding", spec())
            .unwrap();
        let claim = store
            .claim_next_operation("cgroup-worker", 60)
            .unwrap()
            .unwrap();
        let root =
            std::env::temp_dir().join(format!("vectolith-cgroup-root-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&root).unwrap();
        assert!(matches!(
            store.bind_instance_cgroup(
                claim.operation.id,
                "intruder",
                instance.id,
                root.clone(),
                2 * 1024 * 1024,
                100_000,
                100_000,
                128
            ),
            Err(TenancyStoreError::OperationClaimLost)
        ));
        let binding = store
            .bind_instance_cgroup(
                claim.operation.id,
                "cgroup-worker",
                instance.id,
                root.clone(),
                2 * 1024 * 1024,
                200_000,
                100_000,
                128,
            )
            .unwrap();
        assert_eq!(binding.relative_path, instance.id.to_string());
        assert_eq!(store.get_instance_cgroup(instance.id).unwrap(), binding);
        assert_eq!(
            store.list_instance_cgroups().unwrap(),
            vec![binding.clone()]
        );
        assert!(matches!(
            store.bind_instance_cgroup(
                claim.operation.id,
                "cgroup-worker",
                instance.id,
                root.clone(),
                4 * 1024 * 1024,
                200_000,
                100_000,
                128
            ),
            Err(TenancyStoreError::CgroupBindingConflict)
        ));
        assert!(matches!(
            store.remove_instance_cgroup_binding(claim.operation.id, "intruder", instance.id),
            Err(TenancyStoreError::OperationClaimLost)
        ));
        assert!(
            store
                .remove_instance_cgroup_binding(claim.operation.id, "cgroup-worker", instance.id,)
                .unwrap()
        );
        assert!(matches!(
            store.get_instance_cgroup(instance.id),
            Err(TenancyStoreError::NotFound)
        ));
        std::fs::remove_dir(root).unwrap();
    }

    #[test]
    fn records_and_authorizes_workloads_only_in_their_tenant() {
        let (store, app, tenant) = setup();
        let workload = WorkloadIdentity {
            id: WorkloadId::new(),
            application_id: app.id,
            tenant_id: tenant.id,
            name: "worker".into(),
            kind: WorkloadKind::ApplicationWorker,
            enabled: true,
        };
        store.register_workload(workload.clone()).unwrap();
        assert_eq!(
            store
                .authorize_workload(app.id, tenant.id, workload.id)
                .unwrap(),
            workload
        );
        assert!(matches!(
            store.authorize_workload(app.id, TenantId::new(), workload.id),
            Err(TenancyStoreError::TenantScopeMismatch)
        ));
    }

    fn drain_provisioning(store: &TenancyStore, worker: &str) {
        let claim = store.claim_next_operation(worker, 60).unwrap().unwrap();
        store
            .complete_operation_claim(
                claim.operation.id,
                worker,
                InstanceState::Failed,
                Some("test failure".into()),
            )
            .unwrap();
    }

    #[test]
    fn lifecycle_start_requires_stopped_instance() {
        let (store, app, tenant) = setup();
        let instance = store
            .create_instance(app.id, tenant.id, "lifecycle-1", spec())
            .unwrap();
        drain_provisioning(&store, "worker-1");
        let error = store
            .enqueue_lifecycle_operation(app.id, tenant.id, instance.id, "start_instance")
            .unwrap_err();
        assert!(matches!(error, TenancyStoreError::Validation(_)));
        let delete = store
            .enqueue_lifecycle_operation(app.id, tenant.id, instance.id, "delete_instance")
            .unwrap();
        assert_eq!(delete.kind, "delete_instance");
    }

    #[test]
    fn lifecycle_operations_are_coalesced_and_lease_bound() {
        let (store, app, tenant) = setup();
        let instance = store
            .create_instance(app.id, tenant.id, "lifecycle-2", spec())
            .unwrap();
        drain_provisioning(&store, "worker-1");
        let first = store
            .enqueue_lifecycle_operation(app.id, tenant.id, instance.id, "delete_instance")
            .unwrap();
        let second = store
            .enqueue_lifecycle_operation(app.id, tenant.id, instance.id, "delete_instance")
            .unwrap();
        assert_eq!(first.id, second.id);
        let error = store
            .complete_lifecycle_claim(first.id, "worker-1", InstanceState::Deleted, None)
            .unwrap_err();
        assert!(matches!(error, TenancyStoreError::OperationClaimLost));
        assert!(matches!(
            store.enqueue_lifecycle_operation(app.id, tenant.id, instance.id, "reboot"),
            Err(TenancyStoreError::Validation(_))
        ));
        let claim = store.claim_next_operation("worker-1", 60).unwrap().unwrap();
        assert_eq!(claim.operation.kind, "delete_instance");
        store
            .transition_lifecycle_claim(claim.operation.id, "worker-1", InstanceState::Deleting)
            .unwrap();
        let deleted = store
            .complete_lifecycle_claim(claim.operation.id, "worker-1", InstanceState::Deleted, None)
            .unwrap();
        assert_eq!(deleted.state, InstanceState::Deleted);
    }
}

/// Durable workspace volumes.
///
/// A volume is a persisted qcow2 disk owned by one tenant that outlives the
/// instances attached to it. Exactly one instance may hold it at a time;
/// detaching keeps the disk so a replacement guest re-attaches the same data.
impl TenancyStore {
    /// Record a volume and its service-derived disk path. Idempotent on
    /// (application, tenant, idempotency_key); an identical repeat returns the
    /// existing record, a divergent one is rejected.
    pub fn create_volume(&self, request: NewVolume) -> Result<VolumeRecord, TenancyStoreError> {
        let NewVolume {
            id: volume_id,
            application_id,
            tenant_id,
            idempotency_key,
            image_reference,
            disk_path,
            capacity_bytes,
        } = request;
        let idempotency_key = idempotency_key.as_str();
        let image_reference = image_reference.as_str();
        if idempotency_key.trim().is_empty() || idempotency_key.len() > 200 {
            return Err(TenancyStoreError::Validation(
                "volume idempotency key must be 1..=200 characters".into(),
            ));
        }
        if !disk_path.is_absolute() || capacity_bytes == 0 {
            return Err(TenancyStoreError::Validation(
                "invalid volume disk path or capacity".into(),
            ));
        }
        let image = self.resolve_managed_image(image_reference)?;
        if capacity_bytes < image.virtual_size_bytes {
            return Err(TenancyStoreError::Validation(
                "volume capacity is smaller than the managed image".into(),
            ));
        }
        self.ensure_tenant_enabled(application_id, tenant_id)?;
        let now = now_unix();
        let record = VolumeRecord {
            id: volume_id,
            application_id,
            tenant_id,
            idempotency_key: idempotency_key.to_owned(),
            image_reference: image.reference.clone(),
            capacity_bytes,
            disk_path,
            state: VolumeState::Reserved,
            attached_instance: None,
            ssh_host_port: None,
            created_at_unix: now,
            updated_at_unix: now,
        };
        record
            .validate()
            .map_err(|error| TenancyStoreError::Validation(error.to_string()))?;
        let mut conn = self
            .connection
            .lock()
            .map_err(|_| TenancyStoreError::LockPoisoned)?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let existing: Option<String> = tx
            .query_row(
                "SELECT document FROM workspace_volumes
                 WHERE application_id = ?1 AND tenant_id = ?2 AND idempotency_key = ?3",
                params![
                    application_id.to_string(),
                    tenant_id.to_string(),
                    idempotency_key
                ],
                |row| row.get(0),
            )
            .optional()?;
        if let Some(document) = existing {
            let existing: VolumeRecord = serde_json::from_str(&document)?;
            if existing.capacity_bytes != record.capacity_bytes
                || existing.image_reference != record.image_reference
            {
                return Err(TenancyStoreError::IdempotencyConflict);
            }
            return Ok(existing);
        }
        tx.execute(
            "INSERT INTO workspace_volumes
             (id, application_id, tenant_id, idempotency_key, status, attached_instance,
              document, created_at_unix, updated_at_unix)
             VALUES (?1, ?2, ?3, ?4, 'reserved', NULL, ?5, ?6, ?6)",
            params![
                record.id.to_string(),
                application_id.to_string(),
                tenant_id.to_string(),
                idempotency_key,
                serde_json::to_string(&record)?,
                to_sql_u64(now)
            ],
        )?;
        tx.commit()?;
        Ok(record)
    }

    pub fn lookup_volume_by_idempotency(
        &self,
        application_id: ApplicationId,
        tenant_id: TenantId,
        idempotency_key: &str,
    ) -> Result<Option<VolumeRecord>, TenancyStoreError> {
        let conn = self
            .connection
            .lock()
            .map_err(|_| TenancyStoreError::LockPoisoned)?;
        let document: Option<String> = conn
            .query_row(
                "SELECT document FROM workspace_volumes
                 WHERE application_id = ?1 AND tenant_id = ?2 AND idempotency_key = ?3",
                params![
                    application_id.to_string(),
                    tenant_id.to_string(),
                    idempotency_key
                ],
                |row| row.get(0),
            )
            .optional()?;
        match document {
            Some(document) => Ok(Some(serde_json::from_str(&document)?)),
            None => Ok(None),
        }
    }

    pub fn get_volume(&self, volume_id: VolumeId) -> Result<VolumeRecord, TenancyStoreError> {
        let conn = self
            .connection
            .lock()
            .map_err(|_| TenancyStoreError::LockPoisoned)?;
        let document: Option<String> = conn
            .query_row(
                "SELECT document FROM workspace_volumes WHERE id = ?1",
                [volume_id.to_string()],
                |row| row.get(0),
            )
            .optional()?;
        Ok(serde_json::from_str(
            &document.ok_or(TenancyStoreError::NotFound)?,
        )?)
    }

    pub fn list_volumes(
        &self,
        application_id: ApplicationId,
        tenant_id: TenantId,
    ) -> Result<Vec<VolumeRecord>, TenancyStoreError> {
        let conn = self
            .connection
            .lock()
            .map_err(|_| TenancyStoreError::LockPoisoned)?;
        let mut statement = conn.prepare(
            "SELECT document FROM workspace_volumes
             WHERE application_id = ?1 AND tenant_id = ?2 ORDER BY created_at_unix",
        )?;
        let rows = statement.query_map(
            params![application_id.to_string(), tenant_id.to_string()],
            |row| row.get::<_, String>(0),
        )?;
        let mut volumes = Vec::new();
        for row in rows {
            volumes.push(serde_json::from_str(&row?)?);
        }
        Ok(volumes)
    }

    /// Advance a volume's own state (reserved -> creating -> ready/failed).
    pub fn transition_volume(
        &self,
        volume_id: VolumeId,
        next: VolumeState,
    ) -> Result<VolumeRecord, TenancyStoreError> {
        let mut conn = self
            .connection
            .lock()
            .map_err(|_| TenancyStoreError::LockPoisoned)?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let document: Option<String> = tx
            .query_row(
                "SELECT document FROM workspace_volumes WHERE id = ?1",
                [volume_id.to_string()],
                |row| row.get(0),
            )
            .optional()?;
        let mut volume: VolumeRecord =
            serde_json::from_str(&document.ok_or(TenancyStoreError::NotFound)?)?;
        let allowed = matches!(
            (volume.state, next),
            (VolumeState::Reserved, VolumeState::Creating)
                | (VolumeState::Creating, VolumeState::Ready)
                | (VolumeState::Creating, VolumeState::Failed)
                | (VolumeState::Reserved, VolumeState::Failed)
        );
        if !allowed && volume.state != next {
            return Err(TenancyStoreError::InvalidVolumeTransition);
        }
        volume.state = next;
        volume.updated_at_unix = now_unix();
        tx.execute(
            "UPDATE workspace_volumes SET status = ?1, document = ?2, updated_at_unix = ?3
             WHERE id = ?4",
            params![
                next.as_str(),
                serde_json::to_string(&volume)?,
                to_sql_u64(volume.updated_at_unix),
                volume_id.to_string()
            ],
        )?;
        tx.commit()?;
        Ok(volume)
    }

    /// Attach a volume to an instance. Exactly one live instance may hold it;
    /// re-attaching to the same instance is idempotent.
    pub fn attach_volume(
        &self,
        volume_id: VolumeId,
        instance_id: InstanceId,
    ) -> Result<VolumeRecord, TenancyStoreError> {
        let mut conn = self
            .connection
            .lock()
            .map_err(|_| TenancyStoreError::LockPoisoned)?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let volume_document: Option<String> = tx
            .query_row(
                "SELECT document FROM workspace_volumes WHERE id = ?1",
                [volume_id.to_string()],
                |row| row.get(0),
            )
            .optional()?;
        let mut volume: VolumeRecord =
            serde_json::from_str(&volume_document.ok_or(TenancyStoreError::NotFound)?)?;
        let instance_document: Option<String> = tx
            .query_row(
                "SELECT document FROM instances WHERE id = ?1",
                [instance_id.to_string()],
                |row| row.get(0),
            )
            .optional()?;
        let instance: Instance =
            serde_json::from_str(&instance_document.ok_or(TenancyStoreError::NotFound)?)?;
        if instance.ownership.application_id != volume.application_id
            || instance.ownership.tenant_id != volume.tenant_id
        {
            return Err(TenancyStoreError::TenantScopeMismatch);
        }
        if instance.spec.volume_id != Some(volume_id) {
            return Err(TenancyStoreError::Validation(
                "instance was not created for this workspace volume".into(),
            ));
        }
        match volume.attached_instance {
            Some(holder) if holder == instance_id && volume.state == VolumeState::Attached => {
                return Ok(volume);
            }
            Some(_) => return Err(TenancyStoreError::VolumeInUse),
            None => {}
        }
        if !matches!(volume.state, VolumeState::Ready | VolumeState::Reserved) {
            return Err(TenancyStoreError::InvalidVolumeTransition);
        }
        volume.attached_instance = Some(instance_id);
        volume.state = VolumeState::Attached;
        volume.updated_at_unix = now_unix();
        tx.execute(
            "UPDATE workspace_volumes
             SET status = 'attached', attached_instance = ?1, document = ?2, updated_at_unix = ?3
             WHERE id = ?4",
            params![
                instance_id.to_string(),
                serde_json::to_string(&volume)?,
                to_sql_u64(volume.updated_at_unix),
                volume_id.to_string()
            ],
        )
        .map_err(|error| {
            if matches!(error, rusqlite::Error::SqliteFailure(ref e, _) if e.code == rusqlite::ErrorCode::ConstraintViolation)
            {
                TenancyStoreError::VolumeInUse
            } else {
                TenancyStoreError::Database(error)
            }
        })?;
        tx.commit()?;
        Ok(volume)
    }

    /// Detach a volume from an instance, keeping its disk intact.
    pub fn detach_volume(
        &self,
        volume_id: VolumeId,
        instance_id: InstanceId,
    ) -> Result<VolumeRecord, TenancyStoreError> {
        let mut conn = self
            .connection
            .lock()
            .map_err(|_| TenancyStoreError::LockPoisoned)?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let document: Option<String> = tx
            .query_row(
                "SELECT document FROM workspace_volumes WHERE id = ?1",
                [volume_id.to_string()],
                |row| row.get(0),
            )
            .optional()?;
        let mut volume: VolumeRecord =
            serde_json::from_str(&document.ok_or(TenancyStoreError::NotFound)?)?;
        match volume.attached_instance {
            Some(holder) if holder != instance_id => return Err(TenancyStoreError::VolumeInUse),
            Some(_) => {}
            None => {
                return Ok(volume);
            }
        }
        volume.attached_instance = None;
        volume.state = VolumeState::Ready;
        volume.updated_at_unix = now_unix();
        tx.execute(
            "UPDATE workspace_volumes
             SET status = 'ready', attached_instance = NULL, document = ?1, updated_at_unix = ?2
             WHERE id = ?3",
            params![
                serde_json::to_string(&volume)?,
                to_sql_u64(volume.updated_at_unix),
                volume_id.to_string()
            ],
        )?;
        tx.commit()?;
        Ok(volume)
    }

    /// Delete a volume record. Refuses while any instance still holds it.
    pub fn delete_volume(&self, volume_id: VolumeId) -> Result<VolumeRecord, TenancyStoreError> {
        let mut conn = self
            .connection
            .lock()
            .map_err(|_| TenancyStoreError::LockPoisoned)?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let document: Option<String> = tx
            .query_row(
                "SELECT document FROM workspace_volumes WHERE id = ?1",
                [volume_id.to_string()],
                |row| row.get(0),
            )
            .optional()?;
        let volume: VolumeRecord =
            serde_json::from_str(&document.ok_or(TenancyStoreError::NotFound)?)?;
        if volume.attached_instance.is_some() {
            return Err(TenancyStoreError::VolumeInUse);
        }
        tx.execute(
            "DELETE FROM workspace_volumes WHERE id = ?1",
            [volume_id.to_string()],
        )?;
        tx.commit()?;
        Ok(volume)
    }

    /// Reserve one stable host SSH port for a volume and return it. The port is
    /// persisted on the volume so every guest that attaches is reachable at the
    /// same address.
    pub fn allocate_volume_ssh_port(&self, volume_id: VolumeId) -> Result<u16, TenancyStoreError> {
        const PORT_BASE: u16 = 2300;
        const PORT_COUNT: u16 = 100;
        let mut conn = self
            .connection
            .lock()
            .map_err(|_| TenancyStoreError::LockPoisoned)?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let document: Option<String> = tx
            .query_row(
                "SELECT document FROM workspace_volumes WHERE id = ?1",
                [volume_id.to_string()],
                |row| row.get(0),
            )
            .optional()?;
        let mut volume: VolumeRecord =
            serde_json::from_str(&document.ok_or(TenancyStoreError::NotFound)?)?;
        if let Some(port) = volume.ssh_host_port {
            return Ok(port);
        }
        let mut used = std::collections::BTreeSet::new();
        {
            let mut statement =
                tx.prepare("SELECT document FROM workspace_volumes WHERE id != ?1")?;
            let rows =
                statement.query_map([volume_id.to_string()], |row| row.get::<_, String>(0))?;
            for row in rows {
                let other: VolumeRecord = serde_json::from_str(&row?)?;
                if let Some(port) = other.ssh_host_port {
                    used.insert(port);
                }
            }
        }
        {
            let mut statement = tx.prepare("SELECT document FROM instances")?;
            let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
            for row in rows {
                let instance: Instance = serde_json::from_str(&row?)?;
                if instance.state == InstanceState::Deleted {
                    continue;
                }
                if let Some(port) = instance.ssh_host_port {
                    used.insert(port);
                }
            }
        }
        let port = (PORT_BASE..PORT_BASE + PORT_COUNT)
            .find(|port| !used.contains(port))
            .ok_or_else(|| {
                TenancyStoreError::Validation("no free SSH port in the private range".to_owned())
            })?;
        volume.ssh_host_port = Some(port);
        volume.updated_at_unix = now_unix();
        tx.execute(
            "UPDATE workspace_volumes SET document = ?1, updated_at_unix = ?2 WHERE id = ?3",
            params![
                serde_json::to_string(&volume)?,
                to_sql_u64(volume.updated_at_unix),
                volume_id.to_string()
            ],
        )?;
        tx.commit()?;
        Ok(port)
    }
}

#[cfg(test)]
mod volume_store_tests {
    use super::*;
    use vm_core::ResourceProfile;

    fn setup() -> (TenancyStore, Application, Tenant) {
        let store = TenancyStore::open_in_memory().unwrap();
        let app = Application {
            id: ApplicationId::new(),
            name: "volumes".into(),
            external_key: "volumes-key".into(),
            enabled: true,
        };
        store.register_application(app.clone()).unwrap();
        let tenant = Tenant {
            id: TenantId::new(),
            application_id: app.id,
            external_subject: "account-volumes".into(),
            enabled: true,
        };
        store.register_tenant(tenant.clone()).unwrap();
        let backing =
            std::env::temp_dir().join(format!("vol-image-{}.qcow2", uuid::Uuid::new_v4()));
        std::fs::write(&backing, b"volume test image").unwrap();
        let digest = sha256_file(&backing).unwrap();
        store
            .register_managed_image(ManagedImage {
                reference: "linux:volume-test".into(),
                guest_os: "linux".into(),
                format: "qcow2".into(),
                sha256: digest,
                backing_path: backing,
                virtual_size_bytes: 1024 * 1024,
                enabled: true,
            })
            .unwrap();
        (store, app, tenant)
    }

    fn volume_path() -> std::path::PathBuf {
        std::env::temp_dir().join(format!("vol-{}.qcow2", uuid::Uuid::new_v4()))
    }

    fn spec(volume_id: Option<VolumeId>) -> InstanceSpec {
        InstanceSpec {
            profile: "workspace".into(),
            resources: ResourceProfile {
                vcpus: 1,
                memory_mib: 1024,
                disk_capacity_bytes: 8 * 1024 * 1024,
            },
            guest_os: "linux".into(),
            image_reference: "linux:volume-test".into(),
            ssh_authorized_keys: Vec::new(),
            volume_id,
        }
    }

    #[test]
    fn application_credentials_and_workspace_volumes_survive_database_reopen() {
        let database = std::env::temp_dir().join(format!(
            "vectolith-volume-reopen-{}.sqlite3",
            uuid::Uuid::new_v4()
        ));
        let app = Application {
            id: ApplicationId::new(),
            name: "volume-reopen".into(),
            external_key: "volume-reopen-key".into(),
            enabled: true,
        };
        let tenant = Tenant {
            id: TenantId::new(),
            application_id: app.id,
            external_subject: "account-volume-reopen".into(),
            enabled: true,
        };
        let api_key = "persisted-api-key-for-restart-test-0001";
        let backing =
            std::env::temp_dir().join(format!("vol-reopen-image-{}.qcow2", uuid::Uuid::new_v4()));
        let volume = {
            let store = TenancyStore::open(&database).unwrap();
            store.register_application(app.clone()).unwrap();
            store.register_tenant(tenant.clone()).unwrap();
            store.register_api_key(app.id, api_key).unwrap();
            std::fs::write(&backing, b"volume reopen image").unwrap();
            let digest = sha256_file(&backing).unwrap();
            store
                .register_managed_image(ManagedImage {
                    reference: "linux:volume-reopen".into(),
                    guest_os: "linux".into(),
                    format: "qcow2".into(),
                    sha256: digest,
                    backing_path: backing.clone(),
                    virtual_size_bytes: 1024 * 1024,
                    enabled: true,
                })
                .unwrap();
            let volume = store
                .create_volume(NewVolume {
                    id: VolumeId::new(),
                    application_id: app.id,
                    tenant_id: tenant.id,
                    idempotency_key: "volume-reopen-key".into(),
                    image_reference: "linux:volume-reopen".into(),
                    disk_path: volume_path(),
                    capacity_bytes: 8 * 1024 * 1024,
                })
                .unwrap();
            volume
        };

        let reopened = TenancyStore::open(&database).unwrap();
        assert_eq!(reopened.authenticate_application(api_key).unwrap(), app.id);
        assert_eq!(reopened.get_volume(volume.id).unwrap(), volume);
        drop(reopened);

        for suffix in ["", "-wal", "-shm"] {
            let mut path = database.as_os_str().to_os_string();
            path.push(suffix);
            let _ = std::fs::remove_file(std::path::PathBuf::from(path));
        }
        let _ = std::fs::remove_file(backing);
    }

    #[test]
    fn volume_create_is_idempotent_and_conflicts_on_divergence() {
        let (store, app, tenant) = setup();
        let path = volume_path();
        let first = store
            .create_volume(NewVolume {
                id: VolumeId::new(),
                application_id: app.id,
                tenant_id: tenant.id,
                idempotency_key: "key-1".to_string(),
                image_reference: "linux:volume-test".to_string(),
                disk_path: path.clone(),
                capacity_bytes: 8 * 1024 * 1024,
            })
            .unwrap();
        let second = store
            .create_volume(NewVolume {
                id: VolumeId::new(),
                application_id: app.id,
                tenant_id: tenant.id,
                idempotency_key: "key-1".to_string(),
                image_reference: "linux:volume-test".to_string(),
                disk_path: path.clone(),
                capacity_bytes: 8 * 1024 * 1024,
            })
            .unwrap();
        assert_eq!(first.id, second.id);
        assert_eq!(first.state, VolumeState::Reserved);
        assert!(matches!(
            store.create_volume(NewVolume {
                id: VolumeId::new(),
                application_id: app.id,
                tenant_id: tenant.id,
                idempotency_key: "key-1".to_string(),
                image_reference: "linux:volume-test".to_string(),
                disk_path: path,
                capacity_bytes: 9 * 1024 * 1024,
            }),
            Err(TenancyStoreError::IdempotencyConflict)
        ));
    }

    #[test]
    fn volume_survives_instance_delete_by_detaching() {
        let (store, app, tenant) = setup();
        let volume = store
            .create_volume(NewVolume {
                id: VolumeId::new(),
                application_id: app.id,
                tenant_id: tenant.id,
                idempotency_key: "key-2".to_string(),
                image_reference: "linux:volume-test".to_string(),
                disk_path: volume_path(),
                capacity_bytes: 8 * 1024 * 1024,
            })
            .unwrap();
        store
            .transition_volume(volume.id, VolumeState::Creating)
            .unwrap();
        store
            .transition_volume(volume.id, VolumeState::Ready)
            .unwrap();
        let instance = store
            .create_instance(app.id, tenant.id, "instance-key", spec(Some(volume.id)))
            .unwrap();
        let attached = store.attach_volume(volume.id, instance.id).unwrap();
        assert_eq!(attached.state, VolumeState::Attached);
        assert_eq!(attached.attached_instance, Some(instance.id));
        // A second guest cannot take a held volume.
        let other = store
            .create_instance(app.id, tenant.id, "instance-key-2", spec(Some(volume.id)))
            .unwrap();
        assert!(matches!(
            store.attach_volume(volume.id, other.id),
            Err(TenancyStoreError::VolumeInUse)
        ));
        assert!(matches!(
            store.delete_volume(volume.id),
            Err(TenancyStoreError::VolumeInUse)
        ));
        // Deleting the first guest releases the disk but keeps the volume.
        let detached = store.detach_volume(volume.id, instance.id).unwrap();
        assert_eq!(detached.state, VolumeState::Ready);
        assert_eq!(detached.attached_instance, None);
        // The replacement guest attaches the very same volume.
        let reattached = store.attach_volume(volume.id, other.id).unwrap();
        assert_eq!(reattached.attached_instance, Some(other.id));
        assert_eq!(reattached.disk_path, volume.disk_path);
    }

    #[test]
    fn volume_ssh_port_is_stable_across_instances() {
        let (store, app, tenant) = setup();
        let volume = store
            .create_volume(NewVolume {
                id: VolumeId::new(),
                application_id: app.id,
                tenant_id: tenant.id,
                idempotency_key: "key-3".to_string(),
                image_reference: "linux:volume-test".to_string(),
                disk_path: volume_path(),
                capacity_bytes: 8 * 1024 * 1024,
            })
            .unwrap();
        let first = store.allocate_volume_ssh_port(volume.id).unwrap();
        let second = store.allocate_volume_ssh_port(volume.id).unwrap();
        assert_eq!(first, second);
        assert!(first >= 2300);
        assert!(store.delete_volume(volume.id).is_ok());
    }
}

/// Everything needed to reserve a durable workspace volume.
///
/// Grouped into one value rather than six positional parameters so callers
/// cannot silently swap the capacity and the idempotency key.
#[derive(Debug, Clone)]
pub struct NewVolume {
    pub id: VolumeId,
    pub application_id: ApplicationId,
    pub tenant_id: TenantId,
    pub idempotency_key: String,
    pub image_reference: String,
    pub disk_path: std::path::PathBuf,
    pub capacity_bytes: u64,
}
