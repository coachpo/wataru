//! The GUI renews this lease only after the privileged service acknowledges
//! its heartbeat. A hung GUI is still a living parent and cannot signal stop.
use super::invalid;
use rustix::fs::{Mode, OFlags, open};
use rustix::process::{Pid, geteuid, getppid};
use std::fs::File;
use std::io::{self, Read};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use tokio::time::{Duration, Instant, sleep};

const LEASE: Duration = Duration::from_secs(15);

pub fn private_file(path: &Path) -> io::Result<File> {
    if !path.is_absolute() {
        return Err(invalid());
    }
    let flags = OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK;
    let file = File::from(open(path, flags, Mode::empty())?);
    let meta = file.metadata()?;
    if !meta.is_file() || meta.uid() != geteuid().as_raw() || meta.mode() & 0o077 != 0 {
        return Err(invalid());
    }
    Ok(file)
}

struct Lease {
    path: PathBuf,
    value: Vec<u8>,
    deadline: Instant,
}

impl Lease {
    fn open(path: PathBuf) -> io::Result<Self> {
        Ok(Self { value: Self::read(&path)?, path, deadline: Instant::now() + LEASE })
    }

    fn read(path: &Path) -> io::Result<Vec<u8>> {
        let mut bytes = vec![];
        private_file(path)?.take(65).read_to_end(&mut bytes)?;
        if bytes.is_empty() || bytes.len() > 64 {
            return Err(invalid());
        }
        Ok(bytes)
    }

    fn check(&mut self, now: Instant) -> io::Result<()> {
        if now >= self.deadline {
            return Err(invalid());
        }
        let value = Self::read(&self.path)?;
        if value != self.value {
            self.value = value;
            self.deadline = now + LEASE;
        }
        Ok(())
    }
}

pub struct Session {
    owner: Pid,
    lease: Option<Lease>,
}

impl Session {
    pub fn open(owner: Pid, path: Option<PathBuf>) -> io::Result<Self> {
        Ok(Self { owner, lease: path.map(Lease::open).transpose()? })
    }

    fn check(&mut self) -> io::Result<()> {
        if let Some(lease) = &mut self.lease {
            lease.check(Instant::now())?;
        }
        if getppid() != Some(self.owner) {
            return Err(invalid());
        }
        Ok(())
    }

    /// 编译期间也要监视租约。上一次检查与编译完成之间可能已撤销，发布就绪前再核对一次。
    pub async fn prepare<T>(&mut self, startup: impl Future<Output = io::Result<T>>) -> io::Result<T> {
        let ready = tokio::select! {
            error = self.expired() => return Err(error),
            result = startup => result?,
        };
        self.check()?;
        Ok(ready)
    }

    pub async fn expired(&mut self) -> io::Error {
        loop {
            sleep(Duration::from_millis(300)).await;
            if let Err(error) = self.check() {
                return error;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::{DirBuilder, OpenOptions, remove_dir, remove_file, rename};
    use std::io::Write;
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};

    #[tokio::test(start_paused = true)]
    async fn a_lease_revoked_during_startup_prevents_readiness() {
        let path = std::env::temp_dir().join(format!("tun-ready-{}", std::process::id()));
        OpenOptions::new().create_new(true).write(true).mode(0o600).open(&path).unwrap().write_all(b"one").unwrap();
        let mut session = Session::open(getppid().unwrap(), Some(path.clone())).unwrap();
        let startup = async {
            remove_file(path).unwrap();
            Ok(())
        };
        let result = session.prepare(startup).await;
        assert!(result.is_err(), "租约已撤回，协议栈仍可报告就绪");
    }

    #[tokio::test(start_paused = true)]
    async fn an_immediately_ready_engine_cannot_outlive_its_parent() {
        let mut session = Session::open(rustix::process::getpid(), None).unwrap();
        assert!(session.prepare(std::future::ready(Ok(()))).await.is_err());
    }

    #[test]
    fn only_a_changed_heartbeat_renews_a_live_lease() {
        let dir = std::env::temp_dir().join(format!("tun-test-{}", std::process::id()));
        DirBuilder::new().mode(0o700).create(&dir).unwrap();
        let path = dir.join("lease");
        let update = |value: &[u8]| {
            let tmp = path.with_extension("tmp");
            OpenOptions::new().create_new(true).write(true).mode(0o600).open(&tmp).unwrap().write_all(value).unwrap();
            rename(tmp, &path).unwrap();
        };
        update(b"one");
        let mut lease = Lease::open(path.clone()).unwrap();
        let initial = lease.deadline;
        update(b"two");
        lease.check(initial - Duration::from_secs(1)).unwrap();
        update(b"two");
        lease.check(initial).unwrap();
        assert!(lease.check(initial + LEASE - Duration::from_secs(1)).is_err());
        let mut lease = Lease::open(path.clone()).unwrap();
        remove_file(path).unwrap();
        assert!(lease.check(Instant::now()).is_err());
        remove_dir(dir).unwrap();
    }
}
