use axum::{
    extract::{DefaultBodyLimit, State},
    http::{HeaderMap, StatusCode},
    routing::{get, post},
    Json, Router,
};
use serde::{Deserialize, Serialize};
use std::{env, net::SocketAddr, path::PathBuf, sync::Arc};
use tokio::net::TcpListener;
use vm_core::{ApplicationId, InstanceSpec};
use vm_runtime::startup::reconcile_before_ready;
use vm_state::{Registry, TenancyStore, TenancyStoreError};

#[derive(Clone)]
struct ServiceState {
    readiness: Arc<Readiness>,
    tenancy: Arc<TenancyStore>,
}

struct Readiness {
    ready: bool,
    unresolved: usize,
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
    Json(HealthResponse { status: "live", service: "vectolith-vm" })
}

async fn ready(State(state): State<ServiceState>) -> (StatusCode, Json<ReadinessResponse>) {
    let status = if state.readiness.ready { "ready" } else { "blocked" };
    let code = if state.readiness.ready { StatusCode::OK } else { StatusCode::SERVICE_UNAVAILABLE };
    (code, Json(ReadinessResponse {
        status,
        service: "vectolith-vm",
        unresolved_recovery_items: state.readiness.unresolved,
    }))
}

fn api_error(error: TenancyStoreError) -> (StatusCode, Json<ErrorResponse>) {
    let (status, code) = match error {
        TenancyStoreError::InvalidCredential => (StatusCode::UNAUTHORIZED, "invalid_api_key"),
        TenancyStoreError::ApplicationDisabled | TenancyStoreError::Disabled => (StatusCode::FORBIDDEN, "application_disabled"),
        TenancyStoreError::NotFound | TenancyStoreError::TenantScopeMismatch => (StatusCode::NOT_FOUND, "tenant_not_found"),
        TenancyStoreError::Validation(_) | TenancyStoreError::IdempotencyConflict => (StatusCode::UNPROCESSABLE_ENTITY, "invalid_request"),
        _ => (StatusCode::INTERNAL_SERVER_ERROR, "internal_error"),
    };
    (status, Json(ErrorResponse { error: code }))
}

async fn create_instance(
    State(state): State<ServiceState>,
    headers: HeaderMap,
    Json(request): Json<CreateInstanceRequest>,
) -> Result<(StatusCode, Json<CreateInstanceResponse>), (StatusCode, Json<ErrorResponse>)> {
    let api_key = headers.get("x-api-key")
        .and_then(|value| value.to_str().ok())
        .ok_or((StatusCode::UNAUTHORIZED, Json(ErrorResponse { error: "missing_api_key" })))?;
    let application_id: ApplicationId = state.tenancy.authenticate_application(api_key).map_err(api_error)?;
    if request.external_subject.trim().is_empty() || request.idempotency_key.trim().is_empty() {
        return Err((StatusCode::UNPROCESSABLE_ENTITY, Json(ErrorResponse { error: "invalid_request" })));
    }
    let tenant = state.tenancy
        .get_tenant_by_external_subject(application_id, &request.external_subject)
        .map_err(api_error)?;
    let instance = state.tenancy.create_instance(
        application_id,
        tenant.id,
        &request.idempotency_key,
        request.spec,
    ).map_err(api_error)?;
    let operation = state.tenancy.get_instance_operation(application_id, tenant.id, instance.id).map_err(api_error)?;
    Ok((StatusCode::ACCEPTED, Json(CreateInstanceResponse { instance, operation })))
}

fn configured_path(variable: &str, default: &str) -> PathBuf {
    env::var_os(variable).map(PathBuf::from).unwrap_or_else(|| PathBuf::from(default))
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let data_dir = configured_path("VECTOLITH_VM_DATA_DIR", "/var/lib/vectolith-vm");
    std::fs::create_dir_all(&data_dir)?;
    let registry_path = env::var_os("VECTOLITH_VM_REGISTRY")
        .map(PathBuf::from).unwrap_or_else(|| data_dir.join("registry.json"));
    let tenancy_path = env::var_os("VECTOLITH_VM_DATABASE")
        .map(PathBuf::from).unwrap_or_else(|| data_dir.join("tenancy.sqlite3"));

    let registry = Registry::open(registry_path)?;
    let tenancy = Arc::new(TenancyStore::open(tenancy_path)?);
    let recovery = reconcile_before_ready(&registry, &tenancy).await?;
    let unresolved = recovery.unresolved();
    let is_ready = recovery.is_ready();

    let listen_address: SocketAddr = env::var("VECTOLITH_VM_LISTEN")
        .unwrap_or_else(|_| "127.0.0.1:8080".to_owned()).parse()?;
    let state = ServiceState {
        readiness: Arc::new(Readiness { ready: is_ready, unresolved }),
        tenancy,
    };
    let app = Router::new()
        .route("/health/live", get(live))
        .route("/health/ready", get(ready))
        .route("/v1/instances", post(create_instance))
        .layer(DefaultBodyLimit::max(64 * 1024))
        .with_state(state);

    let listener = TcpListener::bind(listen_address).await?;
    println!("VECTOLITH VM listening on {listen_address}; readiness={}", if is_ready { "ready" } else { "blocked" });
    axum::serve(listener, app).await?;
    Ok(())
}
