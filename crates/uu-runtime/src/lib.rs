//! Process lifecycle shared by the client and the headless host.
mod account;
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
    /// Run in the foreground using saved authorization. No terminal is required.
    Run,
    /// Enroll or reauthorize this device. Direct login shows a QR on the TTY (SSH: -t).
    Login,
    /// Read saved authorization, or inspect a specific instance with --config.
    Status,
    /// List bound or shared devices for the signed-in account.
    Devices,
    /// Validate local configuration without requesting a ticket.
    CheckConfig,
    /// Print build and paired mapping protocol versions.
    Version,
}

#[derive(Parser)]
#[command(
    version,
    about = "Data-only TCP mapping with direct QR sign-in or a local identity provider",
    after_help = "With a fixed-issuer build, login, devices and status use the current user's role profile by default.\nUse [identity.direct] for built-in sign-in, or identity.provider for a Unix provider.\nThe source default is a loopback test application and needs a test configuration."
)]
struct Cli {
    #[arg(value_enum)]
    action: Action,
    /// TOML for this role. Required for run, check-config and external providers.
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

async fn start(
    role: Role,
    config: Config,
    account: account::Account,
    path: PathBuf,
) -> Result<(), Error> {
    let mut quit = signal(SignalKind::terminate())?;
    let mut interrupt = signal(SignalKind::interrupt())?;
    let stop = CancellationToken::new();
    let monitor = status::Monitor::bind(path)?;
    let (writer, reader) = watch::channel(status::State::new(role));
    let stats = Arc::new(uu_mapping::Stats::default());
    let daemon = runtime::Daemon::new(role, config, account, writer, stats.clone(), stop.clone())?;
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
    let route = matches!(cli.action, Action::Run | Action::CheckConfig);
    let account = match cli.config.as_deref() {
        Some(file) => {
            let mut cfg = Config::load(file, route.then_some(role))?;
            let account = cfg.take_account(role)?;
            if matches!(cli.action, Action::Run) {
                return start(role, cfg, account, status::path(file)).await;
            }
            account
        }
        None if route => return Err(Error::Config("--config PATH is required for routing")),
        None => Config::packaged_account(role)?,
    };
    let response = match (cli.action, cli.config.as_deref()) {
        (Action::Login, _) => json!(account.login(role).await?),
        (Action::Devices, _) => json!(account.devices().await?),
        (Action::CheckConfig, _) => json!({"valid":true,"role":role}),
        // Without an instance path we cannot infer that a service is stopped.
        (Action::Status, None) => json!({"role":role,"identity":account.status().await?.state}),
        (Action::Status, Some(file)) => match status::query(&status::path(file)).await {
            Ok(value) if value["role"] == json!(role) => value,
            Ok(_) => return Err(Error::Config("status belongs to another role")),
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
                ) =>
            {
                json!({"role":role,"session":"stopped","identity":account.status().await?.state})
            }
            Err(error) => return Err(error.into()),
        },
        (Action::Run | Action::Version, _) => unreachable!(),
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
