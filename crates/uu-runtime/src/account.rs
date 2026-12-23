//! The local provider and a direct account deliver different grants.
//! In particular, a direct room does not confer any peer's TURN credentials.
use crate::{Error, Role};
use std::io::{IsTerminal, Write};
use std::net::SocketAddr;
use std::path::Path;
use uu_identity::{Device, Direct, LoginEvent, Provider, Room, Status, Ticket};
use uu_signaling::Signal;

pub enum Account {
    Direct(Box<Direct>),
    Local(Provider),
}

pub enum Grant {
    Room(Room),
    Pair(Ticket),
}

impl Account {
    pub async fn login(&self) -> Result<Status, Error> {
        match self {
            Self::Local(p) => Ok(p.login().await?),
            Self::Direct(client) => {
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
                tokio::select! {
                    _=tokio::signal::ctrl_c()=>Err(uu_identity::Error::Cancelled.into()),
                    response=client.login(&mut show)=>Ok(response?),
                }
            }
        }
    }

    pub async fn status(&self) -> Result<Status, Error> {
        Ok(match self {
            Self::Local(p) => p.status().await?,
            Self::Direct(client) => client.status()?,
        })
    }

    pub async fn devices(&self) -> Result<Vec<Device>, Error> {
        Ok(match self {
            Self::Local(p) => p.devices().await?,
            Self::Direct(client) => client.devices().await?,
        })
    }

    pub async fn room(
        &self,
        role: Role,
        target: Option<&str>,
    ) -> Result<(Grant, Option<uu_identity::LoginLease<'_>>), Error> {
        Ok(match self {
            Self::Local(p) => (Grant::Pair(p.room(role, target).await?), None),
            Self::Direct(client) => {
                let (room, lease) = client.room(role, target).await?;
                (Grant::Room(room), Some(lease))
            }
        })
    }
}

impl Grant {
    pub async fn pair(
        self,
        ca: Option<&Path>,
        local: bool,
        published: impl FnOnce(),
    ) -> Result<Signal, Error> {
        match self {
            Self::Room(room) => Ok(Signal::connect_room(room, ca, local, published).await?),
            Self::Pair(ticket) => {
                if local
                    && !ticket
                        .signaling_server
                        .strip_prefix("wss://")
                        .and_then(|s| s.split('/').next())
                        .and_then(|s| s.parse::<SocketAddr>().ok())
                        .is_some_and(|s| s.ip().is_loopback())
                {
                    return Err(Error::Config(
                        "loopback signaling requires a local IP and port",
                    ));
                }
                Ok(Signal::connect(ticket, ca).await?)
            }
        }
    }
}
