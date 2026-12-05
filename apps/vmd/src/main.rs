mod provisioner;

use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, Path, State},
    http::{HeaderMap, StatusCode},
    routing::{get, post},
};
use serde::{Deserialize, Serialize};
use std::{
    env, fs::OpenOptions, net::SocketAddr, os::fd::AsRawFd, os::unix::fs::OpenOptionsExt,
    path::PathBuf, sync::Arc,
};
use tokio::net::TcpListener;
use vm_core::{ApplicationId, InstanceId, InstanceSpec, OperationId};
use vm_runtime::startup::reconcile_before_ready;
use vm_state::{Registry, TenancyStore, TenancyStoreError};
use vm_storage::ManagedDiskRoot;

#[derive(Clone)]
struct ServiceState {
    readiness: Arc<Readiness>,
    tenancy: Arc<TenancyStore>,
}

struct Readiness {
    ready: bool,
    unresolved: usize,
    acceleration: Option<String>,
}

#[derive(Serialize)]
struct HealthResponse {
    status: &'static str,
    service: &'static str,
}

#[derive(Serialize)]
struct ReadinessResponse {
    status: &'static str,
    service: &'static str,
    unresolved_recovery_items: usize,
    acceleration: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateInstanceRequest {
    external_subject: String,
    idempotency_key: String,
    spec: InstanceSpec,
}

#[derive(Serialize)]
struct CreateInstanceResponse {
    instance: vm_core::Instance,
    operation: vm_state::ProvisioningOperation,
}

#[derive(Serialize)]
struct ErrorResponse {
    error: &'static str,
}

async fn live() -> Json<HealthResponse> {
    Json(HealthResponse {
        status: "live",
        service: "vectolith-vm",
    })
}

async fn ready(State(state): State<ServiceState>) -> (StatusCode, Json<ReadinessResponse>) {
    let status = if state.readiness.ready {
        "ready"
    } else {
        "blocked"
    };
    let code = if state.readiness.ready {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };
    (
        code,
        Json(ReadinessResponse {
            status,
            service: "vectolith-vm",
            unresolved_recovery_items: state.readiness.unresolved,
            acceleration: state.readiness.acceleration.clone(),
        }),
    )
}

fn api_error(error: TenancyStoreError) -> (StatusCode, Json<ErrorResponse>) {
    let (status, code) = match error {
        TenancyStoreError::InvalidCredential => (StatusCode::UNAUTHORIZED, "invalid_api_key"),
        TenancyStoreError::ApplicationDisabled | TenancyStoreError::Disabled => {
            (StatusCode::FORBIDDEN, "application_disabled")
        }
        TenancyStoreError::NotFound | TenancyStoreError::TenantScopeMismatch => {
            (StatusCode::NOT_FOUND, "tenant_not_found")
        }
        TenancyStoreError::Validation(_) | TenancyStoreError::IdempotencyConflict => {
            (StatusCode::UNPROCESSABLE_ENTITY, "invalid_request")
        }
        _ => (StatusCode::INTERNAL_SERVER_ERROR, "internal_error"),
    };
    (status, Json(ErrorResponse { error: code }))
}

async fn create_instance(
    State(state): State<ServiceState>,
    headers: HeaderMap,
    Json(request): Json<CreateInstanceRequest>,
) -> Result<(StatusCode, Json<CreateInstanceResponse>), (StatusCode, Json<ErrorResponse>)> {
    if !state.readiness.ready {
        return Err((
            StatusCode::SERVICE_UNAVAILABLE,
            Json(ErrorResponse {
                error: "service_not_ready",
            }),
        ));
    }
    let application_id: ApplicationId = authenticate(&headers, &state.tenancy)?;
    if request.external_subject.trim().is_empty() || request.idempotency_key.trim().is_empty() {
        return Err((
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(ErrorResponse {
                error: "invalid_request",
            }),
        ));
    }
    if !request.spec.guest_os.eq_ignore_ascii_case("linux") {
        return Err((
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(ErrorResponse {
                error: "unsupported_guest_os",
            }),
        ));
    }
    let tenant = state
        .tenancy
        .get_tenant_by_external_subject(application_id, &request.external_subject)
        .map_err(api_error)?;
    let instance = state
        .tenancy
        .create_instance(
            application_id,
            tenant.id,
            &request.idempotency_key,
            request.spec,
        )
        .map_err(api_error)?;
    let operation = state
        .tenancy
        .get_instance_operation(application_id, tenant.id, instance.id)
        .map_err(api_error)?;
    Ok((
        StatusCode::ACCEPTED,
        Json(CreateInstanceResponse {
            instance,
            operation,
        }),
    ))
}

fn authenticate(
    headers: &HeaderMap,
    tenancy: &TenancyStore,
) -> Result<ApplicationId, (StatusCode, Json<ErrorResponse>)> {
    let api_key = headers
        .get("x-api-key")
        .and_then(|value| value.to_str().ok())
        .ok_or((
            StatusCode::UNAUTHORIZED,
            Json(ErrorResponse {
                error: "missing_api_key",
            }),
        ))?;
    tenancy.authenticate_application(api_key).map_err(api_error)
}

#[derive(Serialize)]
struct LifecycleResponse {
    instance: vm_core::Instance,
    operation: vm_state::ProvisioningOperation,
}

/// Shared handler body for start, stop and delete: authenticate the
/// application, resolve the tenant, queue the durable operation and return it.
async fn lifecycle_request(
    state: &ServiceState,
    headers: &HeaderMap,
    external_subject: &str,
    instance_id: &str,
    kind: &str,
) -> Result<(StatusCode, Json<LifecycleResponse>), (StatusCode, Json<ErrorResponse>)> {
    if !state.readiness.ready {
        return Err((
            StatusCode::SERVICE_UNAVAILABLE,
            Json(ErrorResponse {
                error: "service_not_ready",
            }),
        ));
    }
    let application_id = authenticate(headers, &state.tenancy)?;
    let tenant = state
        .tenancy
        .get_tenant_by_external_subject(application_id, external_subject)
        .map_err(api_error)?;
    let parsed = uuid::Uuid::parse_str(instance_id)
        .map(InstanceId)
        .map_err(|_| {
            (
                StatusCode::NOT_FOUND,
                Json(ErrorResponse {
                    error: "instance_not_found",
                }),
            )
        })?;
    let operation = state
        .tenancy
        .enqueue_lifecycle_operation(application_id, tenant.id, parsed, kind)
        .map_err(lifecycle_error)?;
    let instance = state
        .tenancy
        .get_instance(application_id, tenant.id, parsed)
        .map_err(lifecycle_error)?;
    Ok((
        StatusCode::ACCEPTED,
        Json(LifecycleResponse {
            instance,
            operation,
        }),
    ))
}

fn lifecycle_error(error: TenancyStoreError) -> (StatusCode, Json<ErrorResponse>) {
    match error {
        TenancyStoreError::NotFound => (
            StatusCode::NOT_FOUND,
            Json(ErrorResponse {
                error: "instance_not_found",
            }),
        ),
        TenancyStoreError::Validation(_) => (
            StatusCode::CONFLICT,
            Json(ErrorResponse {
                error: "invalid_instance_state",
            }),
        ),
        other => api_error(other),
    }
}

async fn start_instance(
    State(state): State<ServiceState>,
    headers: HeaderMap,
    Path((external_subject, instance_id)): Path<(String, String)>,
) -> Result<(StatusCode, Json<LifecycleResponse>), (StatusCode, Json<ErrorResponse>)> {
    lifecycle_request(
        &state,
        &headers,
        &external_subject,
        &instance_id,
        "start_instance",
    )
    .await
}

async fn stop_instance(
    State(state): State<ServiceState>,
    headers: HeaderMap,
    Path((external_subject, instance_id)): Path<(String, String)>,
) -> Result<(StatusCode, Json<LifecycleResponse>), (StatusCode, Json<ErrorResponse>)> {
    lifecycle_request(
        &state,
        &headers,
        &external_subject,
        &instance_id,
        "stop_instance",
    )
    .await
}

async fn delete_instance(
    State(state): State<ServiceState>,
    headers: HeaderMap,
    Path((external_subject, instance_id)): Path<(String, String)>,
) -> Result<(StatusCode, Json<LifecycleResponse>), (StatusCode, Json<ErrorResponse>)> {
    lifecycle_request(
        &state,
        &headers,
        &external_subject,
        &instance_id,
        "delete_instance",
    )
    .await
}

async fn get_instance(
    State(state): State<ServiceState>,
    headers: HeaderMap,
    Path((external_subject, instance_id)): Path<(String, String)>,
) -> Result<Json<vm_core::Instance>, (StatusCode, Json<ErrorResponse>)> {
    let application_id = authenticate(&headers, &state.tenancy)?;
    let tenant = state
        .tenancy
        .get_tenant_by_external_subject(application_id, &external_subject)
        .map_err(api_error)?;
    let parsed = uuid::Uuid::parse_str(&instance_id)
        .map(InstanceId)
        .map_err(|_| {
            (
                StatusCode::NOT_FOUND,
                Json(ErrorResponse {
                    error: "instance_not_found",
                }),
            )
        })?;
    let instance = state
        .tenancy
        .get_instance(application_id, tenant.id, parsed)
        .map_err(|error| match error {
            TenancyStoreError::NotFound => (
                StatusCode::NOT_FOUND,
                Json(ErrorResponse {
                    error: "instance_not_found",
                }),
            ),
            other => api_error(other),
        })?;
    Ok(Json(instance))
}

async fn get_operation(
    State(state): State<ServiceState>,
    headers: HeaderMap,
    Path((external_subject, operation_id)): Path<(String, String)>,
) -> Result<Json<vm_state::ProvisioningOperation>, (StatusCode, Json<ErrorResponse>)> {
    let application_id = authenticate(&headers, &state.tenancy)?;
    let tenant = state
        .tenancy
        .get_tenant_by_external_subject(application_id, &external_subject)
        .map_err(api_error)?;
    let parsed = uuid::Uuid::parse_str(&operation_id)
        .map(OperationId)
        .map_err(|_| {
            (
                StatusCode::NOT_FOUND,
                Json(ErrorResponse {
                    error: "operation_not_found",
                }),
            )
        })?;
    let operation = state
        .tenancy
        .get_operation(application_id, tenant.id, parsed)
        .map_err(|error| match error {
            TenancyStoreError::NotFound => (
                StatusCode::NOT_FOUND,
                Json(ErrorResponse {
                    error: "operation_not_found",
                }),
            ),
            other => api_error(other),
        })?;
    Ok(Json(operation))
}

async fn list_instances(
    State(state): State<ServiceState>,
    headers: HeaderMap,
    Path(external_subject): Path<String>,
) -> Result<Json<Vec<vm_core::Instance>>, (StatusCode, Json<ErrorResponse>)> {
    let application_id = authenticate(&headers, &state.tenancy)?;
    let tenant = state
        .tenancy
        .get_tenant_by_external_subject(application_id, &external_subject)
        .map_err(api_error)?;
    let instances = state
        .tenancy
        .list_instances(application_id, tenant.id)
        .map_err(api_error)?;
    Ok(Json(instances))
}

async fn list_operations(
    State(state): State<ServiceState>,
    headers: HeaderMap,
    Path(external_subject): Path<String>,
) -> Result<Json<Vec<vm_state::ProvisioningOperation>>, (StatusCode, Json<ErrorResponse>)> {
    let application_id = authenticate(&headers, &state.tenancy)?;
    let tenant = state
        .tenancy
        .get_tenant_by_external_subject(application_id, &external_subject)
        .map_err(api_error)?;
    let operations = state
        .tenancy
        .list_operations(application_id, tenant.id, None)
        .map_err(api_error)?;
    Ok(Json(operations))
}

async fn list_instance_operations(
    State(state): State<ServiceState>,
    headers: HeaderMap,
    Path((external_subject, instance_id)): Path<(String, String)>,
) -> Result<Json<Vec<vm_state::ProvisioningOperation>>, (StatusCode, Json<ErrorResponse>)> {
    let application_id = authenticate(&headers, &state.tenancy)?;
    let tenant = state
        .tenancy
        .get_tenant_by_external_subject(application_id, &external_subject)
        .map_err(api_error)?;
    let parsed = uuid::Uuid::parse_str(&instance_id)
        .map(InstanceId)
        .map_err(|_| {
            (
                StatusCode::NOT_FOUND,
                Json(ErrorResponse {
                    error: "instance_not_found",
                }),
            )
        })?;
    let operations = state
        .tenancy
        .list_operations(application_id, tenant.id, Some(parsed))
        .map_err(api_error)?;
    Ok(Json(operations))
}
fn configured_path(variable: &str, default: &str) -> PathBuf {
    env::var_os(variable)
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(default))
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let requested_data_dir = configured_path("VECTOLITH_VM_DATA_DIR", "/var/lib/vectolith-vm");
    let data_root = ManagedDiskRoot::open(&requested_data_dir)?;
    let data_dir = data_root.path().to_path_buf();
    let daemon_lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(data_dir.join("daemon.lock"))?;
    if !daemon_lock.metadata()?.file_type().is_file() {
        anyhow::bail!("daemon lock path is not a regular file");
    }
    if unsafe { libc::flock(daemon_lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        anyhow::bail!("another VECTOLITH VM daemon already holds the data-directory lock");
    }
    let registry_path = env::var_os("VECTOLITH_VM_REGISTRY")
        .map(PathBuf::from)
        .unwrap_or_else(|| data_dir.join("registry.json"));
    let tenancy_path = env::var_os("VECTOLITH_VM_DATABASE")
        .map(PathBuf::from)
        .unwrap_or_else(|| data_dir.join("tenancy.sqlite3"));
    for (name, path) in [("registry", &registry_path), ("database", &tenancy_path)] {
        if !path.is_absolute() || path.parent() != Some(data_dir.as_path()) {
            anyhow::bail!("{name} path must be an absolute direct child of VECTOLITH_VM_DATA_DIR");
        }
    }

    let registry = Arc::new(Registry::open(registry_path)?);
    let tenancy = Arc::new(TenancyStore::open(tenancy_path)?);
    let host_profile = match provisioner::preflight(&data_dir) {
        Ok(profile) => Some(profile),
        Err(error) => {
            eprintln!("VECTOLITH VM host preflight failed: {error:#}");
            None
        }
    };
    let recovery = reconcile_before_ready(&registry, &tenancy).await?;
    let unresolved = recovery.unresolved() + usize::from(host_profile.is_none());
    let is_ready = recovery.is_ready() && host_profile.is_some();
    let acceleration = host_profile
        .as_ref()
        .map(|profile| profile.acceleration.clone());

    if let Some(profile) = host_profile.filter(|_| is_ready) {
        let worker_tenancy = tenancy.clone();
        let worker_registry = registry.clone();
        let worker_data_dir = data_dir.clone();
        tokio::spawn(async move {
            provisioner::run(worker_tenancy, worker_registry, worker_data_dir, profile).await;
        });
    }

    let listen_address: SocketAddr = env::var("VECTOLITH_VM_LISTEN")
        .unwrap_or_else(|_| "127.0.0.1:8080".to_owned())
        .parse()?;
    let state = ServiceState {
        readiness: Arc::new(Readiness {
            ready: is_ready,
            unresolved,
            acceleration: acceleration.clone(),
        }),
        tenancy,
    };
    let app = Router::new()
        .route("/health/live", get(live))
        .route("/health/ready", get(ready))
        .route("/v1/instances", post(create_instance))
        .route(
            "/v1/tenants/{external_subject}/instances",
            get(list_instances),
        )
        .route(
            "/v1/tenants/{external_subject}/instances/{instance_id}",
            get(get_instance).delete(delete_instance),
        )
        .route(
            "/v1/tenants/{external_subject}/instances/{instance_id}/start",
            post(start_instance),
        )
        .route(
            "/v1/tenants/{external_subject}/instances/{instance_id}/stop",
            post(stop_instance),
        )
        .route(
            "/v1/tenants/{external_subject}/instances/{instance_id}/operations",
            get(list_instance_operations),
        )
        .route(
            "/v1/tenants/{external_subject}/operations",
            get(list_operations),
        )
        .route(
            "/v1/tenants/{external_subject}/operations/{operation_id}",
            get(get_operation),
        )
        .layer(DefaultBodyLimit::max(64 * 1024))
        .with_state(state);

    let listener = TcpListener::bind(listen_address).await?;
    println!(
        "VECTOLITH VM listening on {listen_address}; readiness={}",
        if is_ready { "ready" } else { "blocked" }
    );
    axum::serve(listener, app).await?;
    Ok(())
}
