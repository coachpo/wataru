//! Process lifecycle shared by the client and the headless host.
mod config;
mod runtime;
mod status;

use clap::{CommandFactory, FromArgMatches, Parser, ValueEnum};
use config::Config;
use serde_json::json;
use std::{io, path::PathBuf, process::ExitCode, sync::Arc};
use tokio::{
    signal::unix::{SignalKind, signal},
    sync::watch,
};
use tokio_util::sync::CancellationToken;
pub use uu_identity::Role;

#[derive(Clone, ValueEnum)]
enum Action {
    /// Start a foreground network process.
    Run,
    /// Ask the configured local provider for interactive enrollment.
    Login,
    /// Read the local process state, or identity status while stopped.
    Status,
    /// List devices authorized by the configured provider.
    Devices,
    /// Validate local configuration without requesting a ticket.
    CheckConfig,
    /// Print build and paired mapping protocol versions.
    Version,
}

#[derive(Parser)]
#[command(
    version,
    about = "Data-only TCP mapping for paired peers; requires an authorized identity provider"
)]
struct Cli {
    #[arg(value_enum)]
    action: Action,
    /// TOML configuration for this role. Required except for version.
    #[arg(long, value_name = "PATH")]
    config: Option<PathBuf>,
}

#[derive(Debug, thiserror::Error)]
enum Error {
    #[error("invalid configuration: {0}")]
    Config(&'static str),
    #[error("local I/O: {0}")]
    Io(#[from] io::Error),
    #[error("mapping session: {0}")]
    Mapping(io::Error),
    #[error("signaling lost; session drain deadline expired")]
    DrainTimeout,
    #[error(transparent)]
    Identity(#[from] uu_identity::Error),
    #[error(transparent)]
    Signal(#[from] uu_signaling::Error),
    #[error(transparent)]
    Rtc(#[from] uu_rtc::Error),
    #[error("data session establishment timed out")]
    Timeout,
}

async fn start(role: Role, config: Config, path: PathBuf) -> Result<(), Error> {
    let mut quit = signal(SignalKind::terminate())?;
    let mut interrupt = signal(SignalKind::interrupt())?;
    let stop = CancellationToken::new();
    let monitor = status::Monitor::bind(path)?;
    let (writer, reader) = watch::channel(status::State::new(role));
    let stats = Arc::new(uu_mapping::Stats::default());
    let daemon = runtime::Daemon::new(role, config, writer, stats.clone(), stop.clone())?;
    let service = daemon.serve();
    tokio::pin!(service);
    let status_result = tokio::select! {
        result=&mut service=>return result,
        result=monitor.serve(reader,stats)=>result,
        _=quit.recv()=>Ok(()),
        _=interrupt.recv()=>Ok(()),
    };
    stop.cancel();
    service.await?;
    Ok(status_result?)
}

async fn main_for(role: Role, cli: Cli) -> Result<(), Error> {
    if matches!(cli.action, Action::Version) {
        println!("{} {}", env!("CARGO_PKG_VERSION"), uu_wire::PROTOCOL);
        return Ok(());
    }
    let file = cli
        .config
        .ok_or(Error::Config("--config PATH is required"))?;
    let cfg = Config::load(&file, role)?;
    let path = status::path(&file);
    let provider = cfg.provider();
    let response = match cli.action {
        Action::Run => return start(role, cfg, path).await,
        Action::Login => json!(provider.login().await?),
        Action::Devices => json!(provider.devices().await?),
        Action::CheckConfig => json!({"valid":true,"role":role}),
        Action::Status => match status::query(&path).await {
            Ok(value) if value["role"] == json!(role) => value,
            Ok(_) => return Err(Error::Config("status belongs to another role")),
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
                ) =>
            {
                json!({"role":role,"session":"stopped","identity":provider.status().await?.state})
            }
            Err(error) => return Err(error.into()),
        },
        Action::Version => unreachable!(),
    };
    println!("{response}");
    Ok(())
}

/// Run one CLI role. Identity authorization is exclusively an explicit login action.
pub async fn run(role: Role) -> ExitCode {
    let name = match role {
        Role::Client => "uu-client",
        Role::Host => "uu-host",
    };
    let args = Cli::command().name(name).get_matches();
    let cli = Cli::from_arg_matches(&args).unwrap_or_else(|e| e.exit());
    match main_for(role, cli).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{error}");
            ExitCode::FAILURE
        }
    }
}
