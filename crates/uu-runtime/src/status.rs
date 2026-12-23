use crate::Role;
use serde::Serialize;
use std::{
    fs::{self, File},
    io::{self, Write},
    net::SocketAddr,
    os::unix::fs::{FileTypeExt, MetadataExt},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{UnixListener, UnixStream},
    sync::watch,
    time::timeout,
};
use uu_mapping::Stats;
use uu_rtc::Route;

#[derive(Clone, Serialize)]
pub struct State {
    role: Role,
    pub generation: u64,
    pub identity: &'static str,
    pub signaling: &'static str,
    pub session: &'static str,
    pub route: &'static str,
    pub listeners: Vec<SocketAddr>,
    pub error: Option<String>,
}

impl State {
    pub fn new(role: Role) -> Self {
        Self {
            role,
            generation: 0,
            identity: "unknown",
            signaling: "offline",
            session: "starting",
            route: "unknown",
            listeners: vec![],
            error: None,
        }
    }

    pub fn route(&mut self, route: Route) {
        self.route = match route {
            Route::Unknown => "unknown",
            Route::Direct => "p2p",
            Route::Relay => "relay",
        };
    }
}

pub fn path(config: &Path) -> PathBuf {
    let mut name = config.as_os_str().to_os_string();
    name.push(".status.sock");
    name.into()
}

#[derive(Serialize)]
struct Record<'a> {
    #[serde(flatten)]
    state: &'a State,
    streams: uu_mapping::Snapshot,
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
            if owner(&path)? != registered {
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

    pub async fn serve(&self, state: watch::Receiver<State>, stats: Arc<Stats>) -> io::Result<()> {
        loop {
            let (mut client, _) = self.listener.accept().await?;
            let reply = serde_json::to_vec(&Record {
                state: &state.borrow(),
                streams: stats.snapshot(),
            })?;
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

        fs::write(&marker, "").unwrap();
        assert!(Monitor::bind(sock.clone()).is_err());
        assert_eq!(fs::read(&marker).unwrap(), Vec::<u8>::new());
    }
}
