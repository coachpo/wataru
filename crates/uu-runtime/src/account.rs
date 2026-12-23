use crate::Error;
use std::io::{IsTerminal, Write};
use uu_identity::{Direct, LoginEvent, Status};

pub async fn login(client: &Direct) -> Result<Status, Error> {
    // A login challenge is a short-lived credential. Do not send it
    // to redirected stdout/stderr, service logs or the JSON response.
    let mut tty = std::fs::OpenOptions::new()
        .write(true)
        .open("/dev/tty")
        .map_err(|_| uu_identity::Error::Cancelled)?;
    if !tty.is_terminal() {
        return Err(uu_identity::Error::Cancelled.into());
    }
    let mut show = |event: LoginEvent<'_>| {
        match event {
            LoginEvent::Qr(qr) => {
                writeln!(tty, "Scan with UU Remote and confirm on your device:\n{qr}")
            }
            LoginEvent::Notice(message) => writeln!(tty, "{message}"),
        }
        .and_then(|_| tty.flush())
        .map_err(|_| uu_identity::Error::Cancelled)
    };
    let status = tokio::select! {
        _=tokio::signal::ctrl_c()=>return Err(uu_identity::Error::Cancelled.into()),
        response=client.login(&mut show)=>response?,
    };
    // A confirmed login is durable even if the optional card upload is interrupted.
    tokio::select! {
        _=tokio::signal::ctrl_c()=>{},
        _=sync_host_card(client)=>{},
    }
    if client.status()?.state != uu_identity::State::Authorized {
        return Err(uu_identity::Error::LoginRequired.into());
    }
    Ok(status)
}

pub async fn sync_host_card(client: &Direct) {
    if let Err(error) = client.sync_host_card().await {
        eprintln!("device card update failed: {error}");
    }
}
