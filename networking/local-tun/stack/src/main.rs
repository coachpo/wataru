//! Unprivileged, per-session packet worker. Never opens a device or changes a route.
mod activity;
mod events;
mod flows;
mod packet;
mod policy;
mod session;

use policy::{Interfaces, Policy};
use rustix::process::{Pid, getppid};
use std::io::{self, BufReader, Write};
use std::os::fd::AsFd;
use std::path::PathBuf;
use std::process::{ExitCode, Stdio};
use tokio::process::Command;
use tokio::signal::unix::{SignalKind, signal};
use tokio::time::{Duration, timeout};

fn invalid() -> io::Error {
    io::Error::other("invalid local tunnel session")
}

async fn run() -> io::Result<()> {
    let owner = getppid();
    if owner.is_none_or(|pid| pid == Pid::INIT) {
        return Err(invalid());
    }
    let mut stop = signal(SignalKind::terminate())?;
    let mut args = std::env::args_os().skip(1).map(PathBuf::from);
    let node = args
        .next()
        .filter(|p| p.is_absolute())
        .ok_or_else(invalid)?;
    let policy = args
        .next()
        .filter(|p| p.is_absolute())
        .ok_or_else(invalid)?;
    if args.next().is_some() {
        return Err(invalid());
    }

    let path = std::env::var_os("WATARU_LOCAL_TUN_CONFIG_PATH").ok_or_else(invalid)?;
    let file = session::private_file(&PathBuf::from(path))?;
    let mut interfaces: Interfaces = serde_json::from_reader(BufReader::new(file))?;
    let lease = interfaces.lease_path.take();
    let device = packet::Device::new(io::stdin().as_fd().try_clone_to_owned()?)?;
    let (events, writer) = events::Events::start(interfaces.activity)?;
    let mut child = Command::new(node)
        .arg(policy)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()?;
    let input = child.stdin.take().ok_or_else(invalid)?;
    let output = child.stdout.take().ok_or_else(invalid)?;
    let result = tokio::select! {
        _ = stop.recv() => Ok(()),
        result = session::expired(owner, lease) => result,
        _ = child.wait() => Err(invalid()),
        r = async {
            let (policy, pump) = timeout(Duration::from_secs(10),
                Policy::attach(input, output, interfaces, events)).await.map_err(|_| invalid())??;
            let (stack, runner, dns, tcp) = packet::build()?;
            io::stdout().write_all(b"{\"ready\":true}\n")?;
            tokio::select! {
                r = pump => r,
                r = runner => r,
                r = device.serve(stack, tcp, dns, policy) => r,
            }
        } => r,
    };

    // Dropping the policy pump closes the child's stdin, even if the GUI died.
    if timeout(Duration::from_secs(1), child.wait()).await.is_err() {
        let _ = child.kill().await;
    }
    let _ = timeout(Duration::from_millis(100), writer).await;
    result
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    if run().await.is_ok() {
        ExitCode::SUCCESS
    } else {
        eprintln!("local-tun-stack: session unavailable");
        ExitCode::FAILURE
    }
}
