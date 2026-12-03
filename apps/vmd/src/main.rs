use axum::{
    extract::State,
    http::StatusCode,
    routing::get,
    Json, Router,
};
use serde::Serialize;
use std::{env, net::SocketAddr, path::PathBuf, sync::Arc};
use tokio::net::TcpListener;
use vm_runtime::startup::reconcile_before_ready;
use vm_state::{Registry, TenancyStore};

#[derive(Clone)]
struct ServiceState {
    readiness: Arc<Readiness>,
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

async fn live() -> Json<HealthResponse> {
    Json(HealthResponse {
        status: "live",
        service: "vectolith-vm",
    })
}

async fn ready(
    State(state): State<ServiceState>,
) -> (StatusCode, Json<ReadinessResponse>) {
    let status = if state.readiness.ready { "ready" } else { "blocked" };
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
        }),
    )
}

fn configured_path(variable: &str, default: &str) -> PathBuf {
    env::var_os(variable)
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(default))
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let data_dir = configured_path(
        "VECTOLITH_VM_DATA_DIR",
        "/var/lib/vectolith-vm",
    );
    std::fs::create_dir_all(&data_dir)?;

    let registry_path = env::var_os("VECTOLITH_VM_REGISTRY")
        .map(PathBuf::from)
        .unwrap_or_else(|| data_dir.join("registry.json"));
    let tenancy_path = env::var_os("VECTOLITH_VM_DATABASE")
        .map(PathBuf::from)
        .unwrap_or_else(|| data_dir.join("tenancy.sqlite3"));

    let registry = Registry::open(registry_path)?;
    let tenancy = TenancyStore::open(tenancy_path)?;

    // Reconcile durable state before the service begins accepting HTTP traffic.
    let recovery = reconcile_before_ready(&registry, &tenancy).await?;
    let unresolved = recovery.unresolved();
    let is_ready = recovery.is_ready();

    let listen_address: SocketAddr = env::var("VECTOLITH_VM_LISTEN")
        .unwrap_or_else(|_| "127.0.0.1:8080".to_owned())
        .parse()?;

    let state = ServiceState {
        readiness: Arc::new(Readiness {
            ready: is_ready,
            unresolved,
        }),
    };

    let app = Router::new()
        .route("/health/live", get(live))
        .route("/health/ready", get(ready))
        .with_state(state);

    let listener = TcpListener::bind(listen_address).await?;
    println!("VECTOLITH VM listening on {listen_address}; readiness={}", if is_ready { "ready" } else { "blocked" });

    axum::serve(listener, app).await?;
    Ok(())
}
