//! Linux port mapping host.
mod account;
mod config;
mod runtime;
mod status;

use clap::{Parser, ValueEnum};
use config::Config;
use serde_json::json;
use std::{io, path::PathBuf, process::ExitCode, sync::Arc};
use tokio::{
    signal::unix::{SignalKind, signal},
    sync::watch,
};
use tokio_util::sync::CancellationToken;
use uu_identity::{Direct, State};

#[derive(Clone, ValueEnum)]
enum Action {
    /// Run in the foreground using saved authorization. No terminal is required.
    Run,
    /// Enroll or reauthorize this device. Direct login shows a QR on the TTY (SSH: -t).
    Login,
    /// Read local authorization and current host status.
    Status,
    /// List bound or shared devices for the signed-in account.
    Devices,
    /// Validate local configuration without requesting a ticket.
    CheckConfig,
    /// Print the host version.
    Version,
}

#[derive(Parser)]
#[command(
    version,
    name = "uu-host",
    about = "Headless TCP port mapping host for UU Remote",
    after_help = "With no action, sign in if necessary and run in the foreground. For unattended use, run 'uu-host login' once, then 'uu-host run'.\nThe authorized viewer selects any TCP target reachable from this host. Source builds default to an isolated loopback test issuer."
)]
struct Cli {
    #[arg(value_enum)]
    action: Option<Action>,
    /// Optional host settings. No configuration is needed in a release package.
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
    config: Config,
    account: Direct,
    path: PathBuf,
    interactive: bool,
) -> Result<(), Error> {
    let mut quit = signal(SignalKind::terminate())?;
    let mut interrupt = signal(SignalKind::interrupt())?;
    let stop = CancellationToken::new();
    account.prepare_state()?;
    let monitor = status::Monitor::bind(path)?;
    let (writer, reader) = watch::channel(status::State::new());
    let stats = Arc::new(uu_mapping::Stats::default());
    if interactive && account.status()?.state != State::Authorized {
        writer.send_modify(|s| {
            s.session = "waiting_login";
            s.identity = "login_required";
        });
        tokio::select! {
            result=account::login(&account)=>{result?;}
            result=monitor.serve(reader.clone(),stats.clone())=>return Ok(result?),
            _=quit.recv()=>return Ok(()),
        }
    }
    let daemon = runtime::Daemon::new(config, account, writer, stats.clone(), stop.clone())?;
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

async fn main_for(cli: Cli) -> Result<(), Error> {
    if matches!(cli.action, Some(Action::Version)) {
        println!("uu-host {}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }
    let run = matches!(cli.action, None | Some(Action::Run | Action::CheckConfig));
    let (config, account) = Config::load(cli.config.as_deref(), run)?;
    let path = status::path(account.state_file());
    let response = match cli.action {
        None | Some(Action::Run) => {
            return start(config, account, path, cli.action.is_none()).await;
        }
        Some(Action::Login) => json!(account::login(&account).await?),
        Some(Action::Devices) => json!(account.devices().await?),
        Some(Action::CheckConfig) => json!({"valid":true,"role":"host"}),
        Some(Action::Status) => match status::query(&path).await {
            Ok(value) if value["role"] == "host" => value,
            Ok(_) => return Err(Error::Config("status belongs to another role")),
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
                ) =>
            {
                json!({"role":"host","session":"stopped","identity":account.status()?.state})
            }
            Err(error) => return Err(error.into()),
        },
        Some(Action::Version) => unreachable!(),
    };
    println!("{response}");
    Ok(())
}

/// Run the Linux host CLI. An explicit run action never opens a terminal.
pub async fn run() -> ExitCode {
    match main_for(Cli::parse()).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{error}");
            ExitCode::FAILURE
        }
    }
}
