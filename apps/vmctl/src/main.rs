use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand};
use std::{env, fs, path::PathBuf};
use uuid::Uuid;
use vm_core::VmConfig;
use vm_runtime::Runtime;
use vm_state::{Registry, RegistryError, VmStatus};

#[derive(Parser)]
#[command(name = "vectolith-vm", version, about = "VECTOLITH VM management CLI")]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    Validate { config: PathBuf },
    Start {
        config: PathBuf,
        #[arg(long)]
        qmp_socket: PathBuf,
        #[arg(long)]
        pidfile: PathBuf,
        #[arg(long)]
        registry: Option<PathBuf>,
    },
    Status { qmp_socket: PathBuf },
    Shutdown { qmp_socket: PathBuf, #[arg(long)] registry: Option<PathBuf> },
    List { #[arg(long)] registry: Option<PathBuf> },
    Show { uuid: Uuid, #[arg(long)] registry: Option<PathBuf> },
}

fn default_registry_path() -> Result<PathBuf> {
    if let Some(path) = env::var_os("XDG_STATE_HOME") {
        return Ok(PathBuf::from(path).join("vectolith-vm/registry.json"));
    }
    let home = env::var_os("HOME").context("HOME is not set; pass --registry explicitly")?;
    Ok(PathBuf::from(home).join(".local/state/vectolith-vm/registry.json"))
}

fn open_registry(path: Option<PathBuf>) -> Result<Registry> {
    Ok(Registry::open(path.unwrap_or(default_registry_path()?))?)
}

fn load_config(path: &PathBuf) -> Result<VmConfig> {
    let raw = fs::read_to_string(path)
        .with_context(|| format!("reading {}", path.display()))?;
    Ok(toml::from_str(&raw)?)
}

fn begin_start(registry: &Registry, vm: &VmConfig, qmp: PathBuf, pid: PathBuf) -> Result<()> {
    match registry.get(vm.vm.uuid) {
        Ok(record) => {
            if matches!(record.status, VmStatus::Running | VmStatus::Starting | VmStatus::Stopping) {
                bail!("VM {} is already in state {}", vm.vm.name, record.status.as_str());
            }
            registry.transition(vm.vm.uuid, VmStatus::Starting, None)?;
        }
        Err(RegistryError::NotFound(_)) => {
            registry.register(vm.clone(), qmp, pid)?;
            registry.transition(vm.vm.uuid, VmStatus::Starting, None)?;
        }
        Err(error) => return Err(error.into()),
    }
    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    let runtime = Runtime::default();

    match cli.command {
        Commands::Validate { config } => {
            let vm = load_config(&config)?;
            vm.validate_for_initial_backend()?;
            println!("Configuration valid: {}", vm.vm.name);
        }
        Commands::Start { config, qmp_socket, pidfile, registry: registry_path } => {
            let vm = load_config(&config)?;
            vm.validate_for_initial_backend()?;
            let registry = open_registry(registry_path)?;
            begin_start(&registry, &vm, qmp_socket.clone(), pidfile.clone())?;

            if let Err(error) = runtime.start(&vm, &qmp_socket, &pidfile) {
                let _ = registry.transition(vm.vm.uuid, VmStatus::Failed, Some(error.to_string()));
                return Err(error);
            }
            if let Err(error) = Runtime::wait_for_socket(&qmp_socket, 50).await {
                let _ = registry.transition(vm.vm.uuid, VmStatus::Failed, Some(error.to_string()));
                return Err(error);
            }
            registry.transition(vm.vm.uuid, VmStatus::Running, None)?;
            println!("VM launched: {} ({})", vm.vm.name, vm.vm.uuid);
        }
        Commands::Status { qmp_socket } => {
            println!("{}", Runtime::qmp_command(&qmp_socket, "query-status").await?);
        }
        Commands::Shutdown { qmp_socket, registry: registry_path } => {
            let registry = open_registry(registry_path)?;
            let record = registry.list()?.into_iter()
                .find(|item| item.qmp_socket == qmp_socket)
                .context("VM not found in registry for this QMP socket")?;
            registry.transition(record.config.vm.uuid, VmStatus::Stopping, None)?;
            if let Err(error) = Runtime::qmp_command(&qmp_socket, "system_powerdown").await {
                let _ = registry.transition(
                    record.config.vm.uuid,
                    VmStatus::Failed,
                    Some(error.to_string()),
                );
                return Err(error);
            }
            println!("Graceful shutdown requested for {}", record.config.vm.name);
        }
        Commands::List { registry: registry_path } => {
            let registry = open_registry(registry_path)?;
            for record in registry.list()? {
                println!(
                    "{}\t{}\t{}",
                    record.config.vm.uuid,
                    record.status.as_str(),
                    record.config.vm.name
                );
            }
        }
        Commands::Show { uuid, registry: registry_path } => {
            let registry = open_registry(registry_path)?;
            println!("{}", serde_json::to_string_pretty(&registry.get(uuid)?)?);
        }
    }
    Ok(())
}
