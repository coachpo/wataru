//! 单实例监管通道：PID 文件用于定位，状态目录中的 Unix 套接字核对归属。
//!
//! PID 只说明去哪里找监管者。能否查询或停止由持有套接字的进程判断，绝不向 PID 发信号：
//! 它可能已被无关进程复用。文件名、套接字名和清理锁在新旧版本之间共用，不能改变。

use crate::{
    config::file_fault,
    fault::{Fault, Result},
};
use socket2::{Domain, SockAddr, Socket, Type};
use std::{
    env,
    fs::{self, File, OpenOptions, Permissions},
    io::{self, ErrorKind, Read, Write},
    os::unix::{
        fs::{FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt},
        net::{SocketAddr, UnixListener as StdListener},
    },
    path::{Path, PathBuf},
    sync::Mutex,
    thread,
    time::Duration,
};
use tokio::net::{UnixListener, UnixStream};

/// 读取 PID 文件，不存在时返回 `None`。
///
/// 监管者先独占创建文件再写入内容，刚创建时读到空文件不是损坏。
pub fn read_pid(pid_file: &Path) -> Result<Option<u32>> {
    for _ in 0..20 {
        match fs::metadata(pid_file) {
            Ok(info) if info.len() == 0 => thread::sleep(Duration::from_millis(1)),
            _ => break,
        }
    }
    match File::open(pid_file) {
        Ok(file) => parse_pid(&file, pid_file).map(Some),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(file_fault(&error, &pid_file.to_string_lossy())),
    }
}

fn parse_pid(mut file: &File, pid_file: &Path) -> Result<u32> {
    let mut text = String::new();
    file.read_to_string(&mut text).map_err(|error| file_fault(&error, &pid_file.to_string_lossy()))?;
    let pid = text.trim();
    let canonical = pid.starts_with(|c: char| c.is_ascii_digit() && c != '0');
    pid.parse()
        .ok()
        .filter(|_| canonical)
        .ok_or_else(|| Fault::plain(format!("pid 文件内容无效: {}", pid_file.display())))
}

fn socket_name(pid: u32) -> String {
    format!(".wataru-{pid}.sock")
}

fn directory(pid_file: &Path) -> &Path {
    pid_file.parent().filter(|parent| !parent.as_os_str().is_empty()).unwrap_or(Path::new("."))
}

/// 对监管套接字执行一次同步操作。地址的长度上限约 100 字节，较深的状态目录要切换过去改用相对名称。
fn at_socket<T>(pid_file: &Path, pid: u32, work: impl FnOnce(&Path) -> io::Result<T>) -> io::Result<T> {
    static CURRENT: Mutex<()> = Mutex::new(());
    let (directory, name) = (directory(pid_file), socket_name(pid));
    let path = directory.join(&name);
    if SocketAddr::from_pathname(&path).is_ok() {
        return work(&path);
    }
    // 当前目录可能已被删除。这同样报 ENOENT，不能让调用方误认为没有监听者。
    let unusable = |error| io::Error::other(format!("当前目录已不可用，请换一个目录执行: {error}"));
    let _guard = CURRENT.lock().expect("工作目录锁");
    let previous = env::current_dir().map_err(unusable)?;
    env::set_current_dir(directory)?;
    let result = work(Path::new(&name));
    env::set_current_dir(previous).map_err(unusable)?;
    result
}

/// 连接监管者。`ENOENT` 与 `ECONNREFUSED` 说明没有监听者，其余错误不能当作实例已停止。
pub fn connect(pid_file: &Path, pid: u32) -> io::Result<UnixStream> {
    // Linux 上监听队列满时 connect 本身就会阻塞。先设非阻塞，原样返回 EAGAIN。
    let socket = Socket::new(Domain::UNIX, Type::STREAM, None)?;
    socket.set_nonblocking(true)?;
    at_socket(pid_file, pid, |path| socket.connect(&SockAddr::unix(path)?))?;
    UnixStream::from_std(socket.into())
}

/// 连接失败是否说明监管者已不存在。
pub fn is_absent(error: &io::Error) -> bool {
    matches!(error.kind(), ErrorKind::NotFound | ErrorKind::ConnectionRefused)
}

/// 本进程持有的监管通道。
pub struct Channel {
    listener: UnixListener,
    socket: PathBuf,
    pid_file: PathBuf,
}

impl Channel {
    /// 先监听再独占创建 PID 文件：PID 一旦可见就能接受请求。
    pub fn open(pid_file: &Path) -> Result<Self> {
        let pid = std::process::id();
        let failed = |error: io::Error| Fault::plain(format!("监管通道启动失败: {}", Fault::from(error)));
        let listener = at_socket(pid_file, pid, |path| StdListener::bind(path)).map_err(failed)?;
        listener.set_nonblocking(true).map_err(failed)?;
        let channel = Self {
            listener: UnixListener::from_std(listener).map_err(failed)?,
            socket: directory(pid_file).join(socket_name(pid)),
            pid_file: pid_file.to_owned(),
        };
        let publish = || {
            fs::set_permissions(&channel.socket, Permissions::from_mode(0o600))?;
            let mut file = OpenOptions::new().write(true).create_new(true).mode(0o600).open(pid_file)?;
            if let Err(error) = file.write_all(format!("{pid}\n").as_bytes()) {
                // 空文件或半个号码会阻止之后的启动。保持描述符打开，只撤下本次独占创建的记录。
                if let (Ok(ours), Ok(current)) = (file.metadata(), fs::symlink_metadata(pid_file))
                    && (ours.dev(), ours.ino()) == (current.dev(), current.ino())
                {
                    fs::remove_file(pid_file)?;
                }
                return Err(error);
            }
            Ok::<_, io::Error>(())
        };
        if let Err(error) = publish() {
            let _ = fs::remove_file(&channel.socket);
            let reason = Fault::from(error);
            return Err(Fault::plain(format!("无法写入 pid 文件 {}: {reason}", pid_file.display())));
        }
        Ok(channel)
    }

    pub async fn accept(&self) -> io::Result<UnixStream> {
        Ok(self.listener.accept().await?.0)
    }

    /// 释放实例。先撤下仍属于本进程的 PID 文件，再关闭套接字：PID 可见期间通道必须可连接，
    /// 否则并发的启动者会把它当作失效记录接管。
    pub fn close(self) -> Result<()> {
        let unlink = |path: &Path| match fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
            Err(error) => Err(Fault::syscall("unlink", &error, path.display())),
        };
        let owned = match read_pid(&self.pid_file) {
            Ok(Some(pid)) if pid == std::process::id() => unlink(&self.pid_file),
            Ok(_) => Ok(()),
            Err(fault) => Err(fault),
        };
        owned.and(unlink(&self.socket))
    }
}

/// 清理一条没有监听者的 PID 记录。`query` 在取得互斥后重查实例，返回是否仍有应答。
pub async fn clear_stale<F>(pid_file: &Path, pid: u32, query: impl FnOnce() -> F) -> Result<()>
where
    F: Future<Output = Result<bool>>,
{
    let changed = || Fault::plain("监管状态已变化，请重新查询");
    let record = Claim::take(pid_file)?;
    // 同目录的不同角色可能留下同一 PID。只有复核之前已存在的旧套接字才能删除，
    // 并且要共用目录的互斥，不能在另一清理者释放名称后误删新通道。
    let address = directory(pid_file).join(socket_name(pid));
    let stale = socket_identity(&address)?;
    let _directory = stale.map(|_| Claim::take(directory(pid_file))).transpose()?;

    // 复用旧 PID 的新监管者可能已经在监听，只重查状态，不重发停止。
    if query().await? {
        return Err(changed());
    }
    let current = match fs::metadata(pid_file) {
        Ok(info) => Some((info.dev(), info.ino())),
        Err(error) if error.kind() == ErrorKind::NotFound => None,
        Err(error) => return Err(file_fault(&error, &pid_file.to_string_lossy())),
    };
    // 只借用描述符，macOS 的 flock 必须由 record 持有到 unlink 完成。
    if current != Some(record.identity) || parse_pid(&record.file, pid_file)? != pid {
        return Err(changed());
    }
    let remove = |path: &Path| fs::remove_file(path).map_err(|error| Fault::syscall("unlink", &error, path.display()));
    if stale.is_some() && socket_identity(&address)? == stale {
        remove(&address)?;
    }
    remove(pid_file)
}

/// 链接本身是套接字时返回它的身份。
fn socket_identity(path: &Path) -> Result<Option<(u64, u64)>> {
    match fs::symlink_metadata(path) {
        Ok(info) if info.file_type().is_socket() => Ok(Some((info.dev(), info.ino()))),
        Ok(_) => Ok(None),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

/// 对一个文件或目录的跨进程互斥，进程退出时由内核释放。持有期间 inode 不会被复用。
struct Claim {
    file: File,
    identity: (u64, u64),
    #[cfg(target_os = "linux")]
    _lock: StdListener,
}

impl Claim {
    fn take(path: &Path) -> Result<Self> {
        Self::acquire(path).map_err(|error| match error.kind() {
            ErrorKind::AddrInUse | ErrorKind::WouldBlock => Fault::plain("监管状态正在清理，请重新查询"),
            _ => error.into(),
        })
    }

    #[cfg(target_os = "linux")]
    fn acquire(path: &Path) -> io::Result<Self> {
        use std::os::{linux::net::SocketAddrExt, unix::net::SocketAddr};
        let file = File::open(path)?;
        let info = file.metadata()?;
        let (dev, ino) = (info.dev(), info.ino());
        // 只占用内核中的名称，不创建锁文件；目录别名和工作目录都不影响归属判断。
        let address = SocketAddr::from_abstract_name(format!("wataru-clean-{dev}-{ino}"))?;
        Ok(Self { file, identity: (dev, ino), _lock: StdListener::bind_addr(&address)? })
    }

    #[cfg(target_os = "macos")]
    fn acquire(path: &Path) -> io::Result<Self> {
        let file = File::open(path)?;
        // 与以 O_EXLOCK 打开文件取得的是同一种锁。
        rustix::fs::flock(&file, rustix::fs::FlockOperation::NonBlockingLockExclusive)?;
        let info = file.metadata()?;
        let identity = (info.dev(), info.ino());
        Ok(Self { file, identity })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Directory(PathBuf);

    impl Directory {
        fn new(name: &str) -> Self {
            // 故意超过套接字地址的长度上限。
            let path = env::temp_dir().join(format!("{name}-{}", std::process::id())).join("深".repeat(40));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn pid_file(&self) -> PathBuf {
            self.0.join("client.pid")
        }
    }

    impl Drop for Directory {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(self.0.parent().unwrap());
        }
    }

    #[tokio::test]
    async fn one_instance_owns_the_record_until_it_closes() {
        let directory = Directory::new("instance-own");
        let pid_file = directory.pid_file();
        assert_eq!(read_pid(&pid_file).unwrap(), None);
        let channel = Channel::open(&pid_file).unwrap();
        let pid = std::process::id();
        assert_eq!(read_pid(&pid_file).unwrap(), Some(pid));
        assert_eq!(fs::metadata(&channel.socket).unwrap().mode() & 0o777, 0o600);
        let (client, server) = tokio::join!(async { connect(&pid_file, pid).unwrap() }, channel.accept());
        drop((client, server.unwrap()));
        assert!(Channel::open(&pid_file).err().unwrap().to_string().starts_with("监管通道启动失败"));
        channel.close().unwrap();
        assert_eq!(fs::read_dir(&directory.0).unwrap().count(), 0);
        assert!(is_absent(&connect(&pid_file, pid).unwrap_err()));
    }

    /// 在独立进程中限制文件大小，允许创建 PID 文件而不允许写入任何字节。
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_failed_pid_write_allows_an_immediate_restart() {
        const CHILD: &str = "WATARU_TEST_PID_WRITE_LIMIT";
        if let Some(path) = env::var_os(CHILD) {
            let error = Channel::open(Path::new(&path)).err().expect("写入应当失败");
            assert!(error.to_string().contains("无法写入 pid 文件"), "{error}");
            return;
        }
        let directory = Directory::new("instance-write");
        let pid_file = directory.pid_file();
        let output = std::process::Command::new("/bin/sh")
            .current_dir(&directory.0)
            .args(["-ec", r#"trap '' XFSZ; ulimit -f 0; exec "$@""#, "sh"])
            .arg(env::current_exe().unwrap())
            .args(["--exact", "instance::tests::a_failed_pid_write_allows_an_immediate_restart"])
            .env(CHILD, &pid_file)
            .output()
            .unwrap();
        assert!(output.status.success() && String::from_utf8_lossy(&output.stdout).contains("1 passed"), "{output:?}");
        assert_eq!(fs::read_dir(&directory.0).unwrap().count(), 0, "发布失败遗留监管记录");
        Channel::open(&pid_file).unwrap().close().unwrap();
    }

    #[tokio::test]
    async fn another_processs_record_is_left_alone() {
        let directory = Directory::new("instance-other");
        let pid_file = directory.pid_file();
        let channel = Channel::open(&pid_file).unwrap();
        fs::write(&pid_file, "1\n").unwrap();
        channel.close().unwrap();
        assert_eq!(read_pid(&pid_file).unwrap(), Some(1));
        for text in ["", "0", "+5", "-1", "12x", "99999999999"] {
            fs::write(&pid_file, text).unwrap();
            assert!(read_pid(&pid_file).unwrap_err().to_string().starts_with("pid 文件内容无效"), "{text}");
        }
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_full_queue_neither_blocks_nor_means_absent() {
        let directory = Directory::new("instance-backlog");
        let pid_file = directory.pid_file();
        let pid = 4_000_002;
        let listener = at_socket(&pid_file, pid, |path| StdListener::bind(path)).unwrap();
        // Linux 的 backlog 为 0 时仍能排入一个连接。一直不 accept，直到第二次连接返回。
        socket2::SockRef::from(&listener).listen(0).unwrap();
        let _queued = connect(&pid_file, pid).unwrap();
        let attempt = tokio::task::spawn_blocking(move || connect(&pid_file, pid));
        let result = crate::clock::within(Duration::from_secs(3), attempt).await;
        drop(listener);
        let error = result.expect("监管连接在已满的队列上阻塞").unwrap().unwrap_err();
        assert_eq!(error.kind(), ErrorKind::WouldBlock);
        assert!(!is_absent(&error));
    }

    #[tokio::test]
    async fn stale_records_are_cleared_with_their_socket() {
        let directory = Directory::new("instance-stale");
        let pid_file = directory.pid_file();
        let pid = 4_000_000;
        let socket = directory.0.join(socket_name(pid));
        drop(at_socket(&pid_file, pid, |path| StdListener::bind(path)).unwrap());
        fs::write(&pid_file, format!("{pid}\n")).unwrap();
        assert!(is_absent(&connect(&pid_file, pid).unwrap_err()));
        // 复核时已有应答，或记录已被替换，都不能删除。
        assert!(clear_stale(&pid_file, pid, || async { Ok(true) }).await.is_err());
        let replaced = clear_stale(&pid_file, pid, || async {
            fs::remove_file(&pid_file).unwrap();
            fs::write(&pid_file, format!("{pid}\n")).unwrap();
            Ok(false)
        });
        assert_eq!(replaced.await.unwrap_err().to_string(), "监管状态已变化，请重新查询");
        assert!(socket.exists());
        clear_stale(&pid_file, pid, || async { Ok(false) }).await.unwrap();
        assert_eq!(fs::read_dir(&directory.0).unwrap().count(), 0);
    }

    #[tokio::test]
    async fn only_one_cleaner_proceeds() {
        let directory = Directory::new("instance-race");
        let pid_file = directory.pid_file();
        fs::write(&pid_file, "4000001\n").unwrap();
        let second = clear_stale(&pid_file, 4_000_001, || async {
            let nested = clear_stale(&pid_file, 4_000_001, || async { Ok(false) }).await;
            assert_eq!(nested.unwrap_err().to_string(), "监管状态正在清理，请重新查询");
            Ok(false)
        });
        second.await.unwrap();
        assert!(!pid_file.exists());
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn cleanup_keeps_the_record_open_until_unlink() {
        use rustix::fs::inotify::{CreateFlags, ReadFlags, Reader, WatchFlags, add_watch, init};

        let directory = Directory::new("instance-unlink");
        let pid_file = directory.pid_file();
        fs::write(&pid_file, "4000003\n").unwrap();
        let watch = init(CreateFlags::NONBLOCK).unwrap();
        add_watch(&watch, &directory.0, WatchFlags::DELETE | WatchFlags::CLOSE_NOWRITE).unwrap();
        clear_stale(&pid_file, 4_000_003, || async { Ok(false) }).await.unwrap();

        // 关闭文件会放弃对 inode 的引用，在 macOS 上也会同时释放 flock。
        let mut buffer = [std::mem::MaybeUninit::uninit(); 512];
        let mut reader = Reader::new(watch, &mut buffer);
        assert_eq!(reader.next().unwrap().events(), ReadFlags::DELETE);
    }
}
