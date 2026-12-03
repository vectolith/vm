use rusqlite::{params, Connection, OptionalExtension};
use std::{path::Path, sync::Mutex, time::{SystemTime, UNIX_EPOCH}};
use thiserror::Error;
use vm_core::{
    Application, ApplicationId, Instance, InstanceId, InstanceOwnership, InstanceSpec,
    InstanceState, Tenant, TenantId, WorkloadIdentity, WorkloadId,
};

const SCHEMA_VERSION: i64 = 1;

#[derive(Debug, Error)]
pub enum TenancyStoreError {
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
             PRAGMA synchronous = FULL;"
        )?;
        migrate(&connection)?;
        Ok(Self { connection: Mutex::new(connection) })
    }

    pub fn open_in_memory() -> Result<Self, TenancyStoreError> {
        let connection = Connection::open_in_memory()?;
        connection.execute_batch("PRAGMA foreign_keys = ON;")?;
        migrate(&connection)?;
        Ok(Self { connection: Mutex::new(connection) })
    }

    pub fn register_application(&self, app: Application) -> Result<Application, TenancyStoreError> {
        app.validate().map_err(|error| TenancyStoreError::Validation(error.to_string()))?;
        let mut conn = self.connection.lock().map_err(|_| TenancyStoreError::LockPoisoned)?;
        let tx = conn.transaction()?;
        tx.execute(
            "INSERT INTO applications (id, external_key, enabled, document) VALUES (?1, ?2, ?3, ?4)",
            params![app.id.to_string(), app.external_key, app.enabled, serde_json::to_string(&app)?],
        )?;
        tx.commit()?;
        Ok(app)
    }

    pub fn register_tenant(&self, tenant: Tenant) -> Result<Tenant, TenancyStoreError> {
        tenant.validate().map_err(|error| TenancyStoreError::Validation(error.to_string()))?;
        let mut conn = self.connection.lock().map_err(|_| TenancyStoreError::LockPoisoned)?;
        let tx = conn.transaction()?;
        let enabled: Option<i64> = tx.query_row(
            "SELECT enabled FROM applications WHERE id = ?1",
            [tenant.application_id.to_string()],
            |row| row.get(0),
        ).optional()?;
        match enabled {
            None => return Err(TenancyStoreError::NotFound),
            Some(0) => return Err(TenancyStoreError::Disabled),
            Some(_) => {}
        }
        tx.execute(
            "INSERT INTO tenants (id, application_id, external_subject, document)
             VALUES (?1, ?2, ?3, ?4)",
            params![tenant.id.to_string(), tenant.application_id.to_string(),
                tenant.external_subject, serde_json::to_string(&tenant)?],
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
        spec.validate().map_err(|error| TenancyStoreError::Validation(error.to_string()))?;
        if provisioning_key.trim().is_empty() {
            return Err(TenancyStoreError::IdempotencyConflict);
        }
        let mut conn = self.connection.lock().map_err(|_| TenancyStoreError::LockPoisoned)?;
        let tx = conn.transaction()?;
        let tenant_doc: Option<String> = tx.query_row(
            "SELECT document FROM tenants WHERE id = ?1 AND application_id = ?2",
            params![tenant_id.to_string(), application_id.to_string()],
            |row| row.get(0),
        ).optional()?;
        let tenant: Tenant = serde_json::from_str(
            &tenant_doc.ok_or(TenancyStoreError::TenantScopeMismatch)?
        )?;
        if !tenant.enabled { return Err(TenancyStoreError::Disabled); }
        let app_enabled: i64 = tx.query_row(
            "SELECT enabled FROM applications WHERE id = ?1",
            [application_id.to_string()], |row| row.get(0),
        ).optional()?.ok_or(TenancyStoreError::NotFound)?;
        if app_enabled == 0 { return Err(TenancyStoreError::Disabled); }

        let existing: Option<String> = tx.query_row(
            "SELECT document FROM instances
             WHERE application_id = ?1 AND tenant_id = ?2 AND provisioning_key = ?3",
            params![application_id.to_string(), tenant_id.to_string(), provisioning_key],
            |row| row.get(0),
        ).optional()?;
        if let Some(document) = existing {
            let instance: Instance = serde_json::from_str(&document)?;
            if instance.spec != spec { return Err(TenancyStoreError::IdempotencyConflict); }
            tx.commit()?;
            return Ok(instance);
        }

        let now = now_unix();
        let instance = Instance {
            id: InstanceId::new(),
            ownership: InstanceOwnership {
                application_id, tenant_id, provisioning_key: provisioning_key.to_owned(),
            },
            spec,
            state: InstanceState::Provisioning,
            created_at_unix: now,
            updated_at_unix: now,
        };
        tx.execute(
            "INSERT INTO instances
             (id, application_id, tenant_id, provisioning_key, document)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![instance.id.to_string(), application_id.to_string(),
                tenant_id.to_string(), provisioning_key, serde_json::to_string(&instance)?],
        )?;
        tx.commit()?;
        Ok(instance)
    }

    pub fn register_workload(&self, workload: WorkloadIdentity) -> Result<WorkloadIdentity, TenancyStoreError> {
        workload.validate().map_err(|error| TenancyStoreError::Validation(error.to_string()))?;
        let mut conn = self.connection.lock().map_err(|_| TenancyStoreError::LockPoisoned)?;
        let tx = conn.transaction()?;
        let tenant_exists: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM tenants WHERE id = ?1 AND application_id = ?2)",
            params![workload.tenant_id.to_string(), workload.application_id.to_string()],
            |row| row.get(0),
        )?;
        if !tenant_exists { return Err(TenancyStoreError::TenantScopeMismatch); }
        tx.execute(
            "INSERT INTO workloads (id, application_id, tenant_id, document)
             VALUES (?1, ?2, ?3, ?4)",
            params![workload.id.to_string(), workload.application_id.to_string(),
                workload.tenant_id.to_string(), serde_json::to_string(&workload)?],
        )?;
        tx.commit()?;
        Ok(workload)
    }

    pub fn get_instance(
        &self,
        application_id: ApplicationId,
        tenant_id: TenantId,
        instance_id: InstanceId,
    ) -> Result<Instance, TenancyStoreError> {
        let conn = self.connection.lock().map_err(|_| TenancyStoreError::LockPoisoned)?;
        let document: Option<String> = conn.query_row(
            "SELECT document FROM instances
             WHERE id = ?1 AND application_id = ?2 AND tenant_id = ?3",
            params![instance_id.to_string(), application_id.to_string(), tenant_id.to_string()],
            |row| row.get(0),
        ).optional()?;
        Ok(serde_json::from_str(&document.ok_or(TenancyStoreError::NotFound)?)?)
    }

    pub fn authorize_workload(
        &self,
        application_id: ApplicationId,
        tenant_id: TenantId,
        workload_id: WorkloadId,
    ) -> Result<WorkloadIdentity, TenancyStoreError> {
        let conn = self.connection.lock().map_err(|_| TenancyStoreError::LockPoisoned)?;
        let document: Option<String> = conn.query_row(
            "SELECT document FROM workloads
             WHERE id = ?1 AND application_id = ?2 AND tenant_id = ?3",
            params![workload_id.to_string(), application_id.to_string(), tenant_id.to_string()],
            |row| row.get(0),
        ).optional()?;
        let workload: WorkloadIdentity = serde_json::from_str(
            &document.ok_or(TenancyStoreError::TenantScopeMismatch)?
        )?;
        workload.authorize_scope(application_id, tenant_id)
            .map_err(|_| TenancyStoreError::TenantScopeMismatch)?;
        Ok(workload)
    }
}

fn migrate(connection: &Connection) -> Result<(), TenancyStoreError> {
    let version: i64 = connection.pragma_query_value(None, "user_version", |row| row.get(0))?;
    if version > SCHEMA_VERSION { return Err(TenancyStoreError::UnsupportedSchema(version)); }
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
             PRAGMA user_version = 1;"
        )?;
        tx.commit()?;
    }
    Ok(())
}

fn now_unix() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs()
}

#[cfg(test)]
mod tests {
    use super::*;
    use vm_core::{ResourceProfile, WorkloadKind};

    fn setup() -> (TenancyStore, Application, Tenant) {
        let store = TenancyStore::open_in_memory().unwrap();
        let app = Application { id: ApplicationId::new(), name: "integration".into(),
            external_key: "integration-key".into(), enabled: true };
        store.register_application(app.clone()).unwrap();
        let tenant = Tenant { id: TenantId::new(), application_id: app.id,
            external_subject: "account-1".into(), enabled: true };
        store.register_tenant(tenant.clone()).unwrap();
        (store, app, tenant)
    }

    fn spec() -> InstanceSpec {
        InstanceSpec { profile: "small".into(), resources: ResourceProfile {
            vcpus: 2, memory_mib: 2048, disk_capacity_bytes: 10_000,
        }, guest_os: "linux".into(), image_reference: "linux-stable".into() }
    }

    #[test]
    fn persists_tenant_scoped_instances_and_idempotency() {
        let (store, app, tenant) = setup();
        let first = store.create_instance(app.id, tenant.id, "request-1", spec()).unwrap();
        let repeated = store.create_instance(app.id, tenant.id, "request-1", spec()).unwrap();
        assert_eq!(first.id, repeated.id);
        assert_eq!(store.get_instance(app.id, tenant.id, first.id).unwrap(), first);
        assert!(matches!(
            store.create_instance(app.id, tenant.id, "request-1", InstanceSpec {
                profile: "large".into(), ..spec()
            }), Err(TenancyStoreError::IdempotencyConflict)
        ));
        assert!(matches!(
            store.get_instance(ApplicationId::new(), tenant.id, first.id),
            Err(TenancyStoreError::NotFound)
        ));
    }

    #[test]
    fn records_and_authorizes_workloads_only_in_their_tenant() {
        let (store, app, tenant) = setup();
        let workload = WorkloadIdentity { id: WorkloadId::new(), application_id: app.id,
            tenant_id: tenant.id, name: "worker".into(), kind: WorkloadKind::ApplicationWorker,
            enabled: true };
        store.register_workload(workload.clone()).unwrap();
        assert_eq!(store.authorize_workload(app.id, tenant.id, workload.id).unwrap(), workload);
        assert!(matches!(
            store.authorize_workload(app.id, TenantId::new(), workload.id),
            Err(TenancyStoreError::TenantScopeMismatch)
        ));
    }
}
