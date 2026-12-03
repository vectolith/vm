use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use std::{fs, path::PathBuf};
use vm_core::VmConfig;
use vm_runtime::Runtime;

#[derive(Parser)]
#[command(name = "vectolith-vm", version, about = "VECTOLITH VM management CLI")]
struct Cli { #[command(subcommand)] command: Commands }

#[derive(Subcommand)]
enum Commands {
    Validate { config: PathBuf },
    Start { config: PathBuf, #[arg(long)] qmp_socket: PathBuf, #[arg(long)] pidfile: PathBuf },
    Status { qmp_socket: PathBuf },
    Shutdown { qmp_socket: PathBuf },
}

fn load_config(path: &PathBuf) -> Result<VmConfig> {
    let raw = fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    Ok(toml::from_str(&raw)?)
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
        Commands::Start { config, qmp_socket, pidfile } => {
            let vm = load_config(&config)?;
            runtime.start(&vm, &qmp_socket, &pidfile)?;
            Runtime::wait_for_socket(&qmp_socket, 50).await?;
            println!("VM launched: {}", vm.vm.name);
        }
        Commands::Status { qmp_socket } => {
            println!("{}", Runtime::qmp_command(&qmp_socket, "query-status").await?);
        }
        Commands::Shutdown { qmp_socket } => {
            println!("{}", Runtime::qmp_command(&qmp_socket, "system_powerdown").await?);
        }
    }
    Ok(())
}
