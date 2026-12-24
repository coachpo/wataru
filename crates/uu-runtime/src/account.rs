use std::io::{IsTerminal, Write};
use uu_identity::{Direct, Error, LoginEvent, State, Status};

/// Sign in on the controlling terminal. Ctrl-C keeps the previous login.
pub async fn sign_in(client: &Direct) -> Result<Status, Error> {
    // A login challenge is a short-lived credential. Do not send it
    // to redirected stdout/stderr, service logs or the JSON response.
    let mut tty = std::fs::OpenOptions::new()
        .write(true)
        .open("/dev/tty")
        .map_err(|_| Error::Cancelled)?;
    if !tty.is_terminal() {
        return Err(Error::Cancelled);
    }
    let mut show = |event: LoginEvent<'_>| {
        match event {
            LoginEvent::Qr(qr) => {
                writeln!(
                    tty,
                    "Scan with UU Remote and confirm on your device:\n{}",
                    qr.terminal()
                )
            }
            LoginEvent::Progress(progress) => writeln!(tty, "{}", progress.notice()),
        }
        .and_then(|_| tty.flush())
        .map_err(|_| Error::Cancelled)
    };
    tokio::select! {
        _=tokio::signal::ctrl_c()=>Err(Error::Cancelled),
        response=client.login(&mut show)=>response,
    }
}

pub(crate) async fn login(client: &Direct) -> Result<Status, Error> {
    let status = sign_in(client).await?;
    // A confirmed login is durable even if the optional card upload is interrupted.
    tokio::select! {
        _=tokio::signal::ctrl_c()=>{},
        _=sync_host_card(client)=>{},
    }
    if client.status()?.state != State::Authorized {
        return Err(Error::LoginRequired);
    }
    Ok(status)
}

pub(crate) async fn sync_host_card(client: &Direct) {
    if let Err(error) = client.sync_host_card().await {
        eprintln!("device card update failed: {error}");
    }
}
