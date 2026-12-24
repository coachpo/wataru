//! A private status socket next to an account file. It also claims that file
//! for one running instance.

use serde::Serialize;
use std::{
    fs::{self, File},
    io::{self, Write},
    os::unix::fs::{FileTypeExt, MetadataExt},
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{UnixListener, UnixStream},
    time::timeout,
};
use uu_rtc::Route;

#[derive(Clone, Serialize)]
pub(crate) struct State {
    role: &'static str,
    pub generation: u64,
    pub identity: &'static str,
    pub signaling: &'static str,
    pub session: &'static str,
    pub route: &'static str,
    pub error: Option<String>,
}

impl State {
    pub fn new() -> Self {
        Self {
            role: "host",
            generation: 0,
            identity: "unknown",
            signaling: "offline",
            session: "starting",
            route: "unknown",
            error: None,
        }
    }

    pub fn route(&mut self, route: Route) {
        self.route = route_name(route);
    }
}

pub fn route_name(route: Route) -> &'static str {
    match route {
        Route::Unknown => "unknown",
        Route::Direct => "p2p",
        Route::Relay => "relay",
    }
}

pub fn path(state_file: &Path) -> PathBuf {
    let mut name = state_file.as_os_str().to_os_string();
    name.push(".status.sock");
    name.into()
}

#[derive(Serialize)]
pub(crate) struct Record<'a> {
    #[serde(flatten)]
    pub state: &'a State,
    pub streams: uu_mapping::Snapshot,
}

/// Read-only: clients send no commands and never receive identity tickets or SDP.
pub struct Monitor {
    listener: UnixListener,
    path: PathBuf,
    _claim: Claim,
    owner: String,
}

struct Claim {
    path: PathBuf,
    guard: File,
}

impl Drop for Claim {
    fn drop(&mut self) {
        if let (Ok(a), Ok(b)) = (self.guard.metadata(), fs::symlink_metadata(&self.path))
            && (a.dev(), a.ino()) == (b.dev(), b.ino())
        {
            let _ = fs::remove_file(&self.path);
        }
    }
}

fn owner(path: &Path) -> io::Result<String> {
    let m = fs::symlink_metadata(path)?;
    if !m.file_type().is_socket() {
        return Err(io::ErrorKind::AlreadyExists.into());
    }
    Ok(format!("uu-status:{}:{}", m.dev(), m.ino()))
}

impl Monitor {
    pub fn bind(path: PathBuf) -> io::Result<Self> {
        // After SIGKILL only reclaim the inode registered by our previous
        // instance. A regular file or another application's socket is not ours.
        let marker = path.with_extension("lock");
        let fresh = File::create_new(&marker);
        let created = fresh.is_ok();
        let guard = match fresh {
            Ok(file) => file,
            Err(e)
                if e.kind() == io::ErrorKind::AlreadyExists
                    && fs::symlink_metadata(&marker)?.is_file() =>
            {
                File::options().read(true).write(true).open(&marker)?
            }
            Err(e) => return Err(e),
        };
        guard.try_lock().map_err(|_| io::ErrorKind::AddrInUse)?;
        let registered = fs::read_to_string(&marker)?;
        if !created && !registered.starts_with("uu-status:") {
            return Err(io::ErrorKind::AlreadyExists.into());
        }
        let claim = Claim {
            path: marker,
            guard,
        };
        if path.try_exists()? {
            // A volume can get another device number when it is mounted again.
            let inode = |owner: &str| owner.rsplit(':').next().map(str::to_owned);
            if inode(&owner(&path)?) != inode(&registered) {
                return Err(io::ErrorKind::AddrInUse.into());
            }
            fs::remove_file(&path)?;
        }
        let listener = UnixListener::bind(&path)?;
        let owner = owner(&path)?;
        let mut monitor = Self {
            listener,
            path,
            _claim: claim,
            owner,
        };
        monitor._claim.guard.set_len(0)?;
        monitor._claim.guard.write_all(monitor.owner.as_bytes())?;
        Ok(monitor)
    }

    pub async fn serve(&self, record: impl Fn() -> serde_json::Value) -> io::Result<()> {
        loop {
            let (mut client, _) = self.listener.accept().await?;
            let reply = record().to_string().into_bytes();
            let _ = timeout(Duration::from_secs(2), client.write_all(&reply)).await;
        }
    }
}

impl Drop for Monitor {
    fn drop(&mut self) {
        if owner(&self.path).is_ok_and(|current| current == self.owner) {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

pub async fn query(path: &Path) -> io::Result<serde_json::Value> {
    timeout(Duration::from_secs(3), async {
        let socket = UnixStream::connect(path).await?;
        let mut reply = Vec::new();
        socket.take(1024 * 1024).read_to_end(&mut reply).await?;
        serde_json::from_slice(&reply).map_err(io::Error::other)
    })
    .await
    .map_err(io::Error::other)?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn status_ownership_survives_collisions_and_leaves_no_files() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("test.sock");
        let marker = sock.with_extension("lock");
        fs::write(&sock, "foreign").unwrap();
        assert!(Monitor::bind(sock.clone()).is_err());
        assert_eq!(fs::read_to_string(&sock).unwrap(), "foreign");
        assert!(!marker.exists());
        fs::remove_file(&sock).unwrap();
        let live = Monitor::bind(sock.clone()).unwrap();
        assert!(Monitor::bind(sock.clone()).is_err());
        assert!(UnixStream::connect(&sock).await.is_ok());
        drop(live);
        assert!(!marker.exists() && !sock.exists());

        // Killed with the machine, and started again from a remounted volume.
        let left = std::os::unix::net::UnixListener::bind(&sock).unwrap();
        let inode = fs::metadata(&sock).unwrap().ino();
        fs::write(&marker, format!("uu-status:1:{}", inode + 1)).unwrap();
        assert!(Monitor::bind(sock.clone()).is_err());
        fs::write(&marker, format!("uu-status:1:{inode}")).unwrap();
        drop((left, Monitor::bind(sock.clone()).unwrap()));

        fs::write(&marker, "").unwrap();
        assert!(Monitor::bind(sock.clone()).is_err());
        assert_eq!(fs::read(&marker).unwrap(), Vec::<u8>::new());
    }
}
