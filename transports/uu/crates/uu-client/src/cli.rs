// SPDX-License-Identifier: GPL-3.0-or-later

use crate::{
    config,
    daemon::{Daemon, Settings},
    error::Error,
    events::{self, Supervisor},
    state::{CONTROL, State, VERSION},
};
use clap::{Args, Parser, Subcommand};
use rustix::process::{Resource, getrlimit, setrlimit};
use serde_json::{Value, json};
use std::{
    io,
    net::SocketAddr,
    path::{Path, PathBuf},
    process::ExitCode,
    sync::Arc,
    time::Duration,
};
use tokio::{
    net::TcpListener,
    signal::unix::{SignalKind, signal},
    sync::watch,
    time::{Instant, sleep, timeout},
};
use tokio_util::sync::CancellationToken;
use uu_identity::{Direct, LoginEvent, serves_accounts};
use uu_mapping::Stats;
use uu_runtime::status::{self, Monitor};
use uu_wire::Target;

/// Sooner than the account client gives up, whose own timeout looks like one
/// of the service.
const LOGIN_LIMIT: Duration = Duration::from_secs(290);
/// A supervising program should not have to kill this process.
const STOP_LIMIT: Duration = Duration::from_secs(4);

#[derive(Parser)]
#[command(
    version,
    name = "uu-client",
    about = "Local TCP endpoint for one target behind a UU Remote port mapping host",
    after_help = "Sign in once with 'uu-client login', pick a device ID from 'uu-client devices',\nthen keep 'uu-client run --device ID' running. Source builds default to an isolated loopback test issuer."
)]
struct Cli {
    #[command(subcommand)]
    action: Action,
    /// Private absolute directory for this client's login and status.
    #[arg(long, global = true, value_name = "DIR")]
    state_dir: Option<PathBuf>,
    /// Trust roots and network scope. Not needed with a release build.
    #[arg(long, global = true, value_name = "PATH")]
    config: Option<PathBuf>,
    /// For a supervising program: one JSON object per line on stdout. Closing stdin ends login and run; a line on it makes run repeat its state.
    #[arg(long, global = true)]
    json: bool,
}

#[derive(Subcommand)]
enum Action {
    /// Keep a session to one device and forward local connections. Never signs in.
    Run(Run),
    /// Enroll this client if necessary and sign in by scanning a QR code.
    Login,
    /// Forget the login on this machine. The device stays registered with the account.
    Logout,
    /// List the other devices of the signed-in account.
    Devices,
    /// Show the running instance, or the saved authorization without one.
    Status,
    /// Print the version, control interface and bundled application.
    Version,
}

#[derive(Args)]
struct Run {
    /// Stable ID from 'uu-client devices'.
    #[arg(long, value_name = "ID")]
    device: String,
    /// TCP target as seen from the host.
    #[arg(long, value_name = "HOST:PORT", default_value = "127.0.0.1:57723", value_parser = target)]
    target: Target,
    /// Loopback address to listen on. Port 0 lets the system choose.
    #[arg(long, value_name = "IP:PORT", default_value = "127.0.0.1:0")]
    listen: SocketAddr,
    /// A port the system must not choose, because the caller is about to use it.
    #[arg(long, value_name = "PORT")]
    avoid_port: Option<u16>,
    /// How long a connection may stay idle after the application closed its
    /// sending side. UU mappings cannot pass a half close on to the target.
    #[arg(long, value_name = "SECONDS", default_value_t = 300, value_parser = clap::value_parser!(u32).range(1..))]
    half_close_timeout: u32,
}

fn target(text: &str) -> Result<Target, &'static str> {
    const FORMAT: &str = "expected HOST:PORT or [IPv6]:PORT";
    let (host, port) = text.rsplit_once(':').ok_or(FORMAT)?;
    let port = port.parse().ok().filter(|p| *p != 0).ok_or(FORMAT)?;
    let bare = host.strip_prefix('[').and_then(|h| h.strip_suffix(']'));
    let host = match bare {
        Some(ip) if ip.parse::<std::net::Ipv6Addr>().is_ok() => ip,
        None if !host.is_empty()
            && !host.contains(|c: char| {
                c.is_whitespace() || c.is_control() || "/@?#[]:".contains(c)
            }) =>
        {
            host
        }
        _ => return Err(FORMAT),
    };
    Ok(Target {
        host: host.into(),
        port,
    })
}

fn shown(target: &Target) -> String {
    if target.host.contains(':') {
        format!("[{}]:{}", target.host, target.port)
    } else {
        format!("{}:{}", target.host, target.port)
    }
}

pub async fn run() -> ExitCode {
    let cli = Cli::parse();
    let json = cli.json;
    match execute(cli).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{error}");
            if json {
                let event =
                    json!({"event":"error","code":error.code(),"message":error.to_string()});
                let _ = events::emit(&event);
            }
            ExitCode::FAILURE
        }
    }
}

fn answer(json: bool, data: Value) -> Result<(), Error> {
    events::emit(&if json { events::result(data) } else { data })?;
    Ok(())
}

async fn execute(cli: Cli) -> Result<(), Error> {
    if matches!(cli.action, Action::Version) {
        if !cli.json {
            println!("uu-client {VERSION}");
            return Ok(());
        }
        return answer(
            true,
            json!({
                "name":"uu-client", "version":VERSION, "control":CONTROL,
                "application":if serves_accounts() {"service"} else {"loopback"},
                "os":std::env::consts::OS, "arch":std::env::consts::ARCH
            }),
        );
    }
    let (session, account) = config::load(cli.config.as_deref(), cli.state_dir.as_deref())?;
    match cli.action {
        Action::Run(options) => serve(options, session, account, cli.json).await,
        Action::Login => {
            let status = if cli.json {
                login(&account).await?
            } else {
                uu_runtime::sign_in(&account).await?
            };
            answer(cli.json, json!(status))
        }
        Action::Logout => {
            account.sign_out()?;
            answer(cli.json, json!(account.status()?))
        }
        Action::Devices => {
            let devices = account.devices().await?;
            answer(cli.json, json!({"devices":devices}))
        }
        Action::Status => {
            let running = match enter(&account) {
                Ok(socket) => status::query(&socket).await,
                Err(error) => Err(error),
            };
            let current = match running {
                Ok(mut record) => {
                    // The instance notices a login or logout a moment later.
                    record["identity"] = json!(account.status()?.state);
                    record
                }
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
                    ) =>
                {
                    json!({"role":"client","session":"stopped","identity":account.status()?.state})
                }
                Err(error) => return Err(error.into()),
            };
            answer(cli.json, current)
        }
        Action::Version => unreachable!(),
    }
}

async fn login(account: &Direct) -> Result<uu_identity::Status, Error> {
    // Whoever reads the code can sign in with it.
    if !events::piped()? {
        return Err(Error::Config("--json login needs a pipe on stdout"));
    }
    let mut show = present;
    tokio::select! {
        _=Supervisor::listen().closed.cancelled_owned()=>Err(uu_identity::Error::Cancelled.into()),
        status=timeout(LOGIN_LIMIT, account.login(&mut show))=>match status {
            Ok(status) => Ok(status?),
            Err(_) => Err(Error::LoginTimeout),
        },
    }
}

fn present(event: LoginEvent<'_>) -> Result<(), uu_identity::Error> {
    let event = match event {
        LoginEvent::Qr(qr) => {
            let modules: String = qr
                .modules()
                .map(|dark| if dark { '1' } else { '0' })
                .collect();
            json!({"event":"qr","width":qr.width(),"modules":modules})
        }
        LoginEvent::Progress(progress) => json!({"event":"progress","state":progress}),
    };
    events::emit(&event).map_err(|_| uu_identity::Error::Cancelled)
}

/// Socket paths are limited to about 100 bytes, less than a long user name
/// below Application Support. Address it relative to its directory.
fn enter(account: &Direct) -> io::Result<PathBuf> {
    let file = account.state_file();
    if let Some(dir) = file.parent() {
        std::env::set_current_dir(dir)?;
    }
    Ok(status::path(Path::new(
        file.file_name().ok_or(io::ErrorKind::InvalidInput)?,
    )))
}

/// One login can hold one session. A predecessor that is still closing its
/// session gets a moment to finish.
async fn claim(account: &Direct) -> Result<Monitor, Error> {
    account.prepare_state()?;
    let socket = enter(account)?;
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match Monitor::bind(socket.clone()) {
            Err(e) if e.kind() == io::ErrorKind::AddrInUse => {
                if Instant::now() >= deadline {
                    return Err(Error::Running);
                }
                sleep(Duration::from_millis(100)).await;
            }
            result => return Ok(result?),
        }
    }
}

/// A login shell on macOS allows 256 open files, fewer than the local
/// connections and sockets this process may hold.
fn allow_files() {
    let mut limit = getrlimit(Resource::Nofile);
    // macOS refuses a higher soft limit even without a hard one.
    let wanted = limit.maximum.unwrap_or(u64::MAX).min(10240);
    if limit.current.is_some_and(|current| current < wanted) {
        limit.current = Some(wanted);
        let _ = setrlimit(Resource::Nofile, limit);
    }
}

async fn serve(
    options: Run,
    session: uu_runtime::Session,
    account: Direct,
    json: bool,
) -> Result<(), Error> {
    if options.device.trim().is_empty() {
        return Err(Error::Config("a device ID is required"));
    }
    if !options.listen.ip().is_loopback() {
        return Err(Error::Config("the listener must be a loopback address"));
    }
    allow_files();
    let mut terminate = signal(SignalKind::terminate())?;
    let mut interrupt = signal(SignalKind::interrupt())?;
    let monitor = claim(&account).await?;
    let mut listener = TcpListener::bind(options.listen).await?;
    if options.listen.port() == 0 && Some(listener.local_addr()?.port()) == options.avoid_port {
        // Bound before the first one is released, so it gets another port.
        listener = TcpListener::bind(options.listen).await?;
    }
    let listen = listener.local_addr()?;
    let target = shown(&options.target);
    eprintln!("listening on {listen} for {target} behind the selected device");
    let mut state = State::new(
        listen,
        account.status()?.state,
        options.device.clone(),
        target,
    );
    state.outside.insert(account.issuer_host().to_owned());
    let (writer, state) = watch::channel(state);
    let stats = Arc::<Stats>::default();
    let stop = CancellationToken::new();
    let settings = Settings {
        device: options.device,
        target: options.target,
        half_closed: Duration::from_secs(options.half_close_timeout.into()),
        session,
    };
    let daemon = Daemon::new(settings, account, writer, stats.clone(), stop.clone())?;
    let service = daemon.serve(listener);
    // Only this interface promises to react to stdin.
    let supervised = async {
        if !json {
            return std::future::pending().await;
        }
        let supervisor = Supervisor::listen();
        tokio::select! {
            result=events::report(state.clone(), stats.clone(), supervisor.asked)=>result,
            _=supervisor.closed.cancelled()=>Ok(()),
        }
    };
    tokio::pin!(service);
    let result = tokio::select! {
        result=&mut service=>return result,
        result=monitor.serve(|| events::record(&state.borrow(), &stats))=>result,
        result=supervised=>result,
        _=terminate.recv()=>Ok(()),
        _=interrupt.recv()=>Ok(()),
    };
    stop.cancel();
    if timeout(STOP_LIMIT, service).await.is_err() {
        eprintln!("the session did not close in time");
    }
    Ok(result?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn targets_need_an_explicit_port_and_an_unambiguous_host() {
        Cli::command().debug_assert();
        for (text, host, port) in [
            ("127.0.0.1:57723", "127.0.0.1", 57723),
            ("exit.lan:443", "exit.lan", 443),
            ("[::1]:8080", "::1", 8080),
        ] {
            let parsed = target(text).unwrap();
            assert_eq!((parsed.host.as_str(), parsed.port), (host, port));
            assert_eq!(shown(&parsed), text);
        }
        for text in [
            "127.0.0.1",
            ":80",
            "a:0",
            "a:65536",
            "::1:80",
            "[a]:80",
            "a b:80",
            "http://a:80",
        ] {
            assert!(target(text).is_err(), "{text}");
        }
    }
}
