//! 父子进程之间的私有通道：一对 Unix 套接字，逐行 JSON。
//!
//! 对端关闭就是父进程或子进程退出的信号。通道会承载本机桥私钥等敏感内容，
//! 因此描述符不得被其他子进程继承。

use serde::{Serialize, de::DeserializeOwned};
use std::{
    collections::VecDeque,
    fs::File,
    io,
    os::{
        fd::{AsRawFd, OwnedFd},
        unix::net::UnixStream as StdUnixStream,
    },
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines},
    net::{
        UnixStream,
        unix::{OwnedReadHalf, OwnedWriteHalf},
    },
    sync::{mpsc, watch},
};

/// 子进程用标准输入承接通道时设置的变量。
pub const ENV: &str = "WATARU_CHANNEL";
/// 待写字节超过此值视为拥塞。只用于可丢弃的事件，应答不受限制。
const CONGESTED: usize = 128 * 1024;

#[derive(Clone)]
pub struct Sender {
    lines: mpsc::UnboundedSender<Vec<u8>>,
    queued: watch::Sender<usize>,
    pending: Arc<AtomicUsize>,
}

pub struct Receiver {
    lines: Lines<BufReader<OwnedReadHalf>>,
    buffered: VecDeque<String>,
}

/// 父进程一端，以及交给子进程的描述符。
pub fn pair() -> io::Result<((Sender, Receiver), OwnedFd)> {
    let (ours, theirs) = StdUnixStream::pair()?;
    Ok((open(ours)?, theirs.into()))
}

/// 由父进程传入的通道。必须在启动任何子进程之前调用，且只能调用一次。
///
/// 只认标准输入：按编号接管其他描述符时，若父进程没有真正传入，会误占本进程刚打开的资源。
pub fn inherited() -> Option<io::Result<(Sender, Receiver)>> {
    std::env::var_os(ENV).filter(|value| value == "stdin")?;
    Some(take_stdin().and_then(|fd| open(fd.into())))
}

/// 取走标准输入，原位换成空设备。
///
/// 描述符 0 不能空着：之后新建的管道会占用它，把这条管道用作子进程的标准输入时，macOS 不会清除
/// 它的“执行时关闭”标志，子进程启动后就没有标准输入。
fn take_stdin() -> io::Result<OwnedFd> {
    let channel = rustix::io::fcntl_dupfd_cloexec(io::stdin(), 3)?;
    let null = File::open("/dev/null")?;
    // SAFETY: 两个描述符都有效。标准输入由整个进程共用，替换后仍然有效。
    if unsafe { libc::dup2(null.as_raw_fd(), 0) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(channel)
}

/// 接管通道的一端。产品中子进程一端来自标准输入，见 [`inherited`]。
pub fn adopt(fd: OwnedFd) -> io::Result<(Sender, Receiver)> {
    open(fd.into())
}

fn open(stream: StdUnixStream) -> io::Result<(Sender, Receiver)> {
    debug_assert!(stream.as_raw_fd() >= 0);
    stream.set_nonblocking(true)?;
    let (read, write) = UnixStream::from_std(stream)?.into_split();
    let (lines, queue) = mpsc::unbounded_channel();
    let pending = Arc::new(AtomicUsize::new(0));
    let (queued, _) = watch::channel(0);
    tokio::spawn(write_lines(write, queue, pending.clone(), queued.clone()));
    let receiver = Receiver { lines: BufReader::new(read).lines(), buffered: VecDeque::new() };
    Ok((Sender { lines, queued, pending }, receiver))
}

async fn write_lines(
    mut out: OwnedWriteHalf,
    mut queue: mpsc::UnboundedReceiver<Vec<u8>>,
    pending: Arc<AtomicUsize>,
    queued: watch::Sender<usize>,
) {
    while let Some(line) = queue.recv().await {
        if out.write_all(&line).await.is_err() {
            break;
        }
        queued.send_replace(pending.fetch_sub(line.len(), Ordering::AcqRel) - line.len());
    }
}

impl Sender {
    /// 对端已经断开时返回 false。
    pub fn send(&self, message: &impl Serialize) -> bool {
        let mut line = serde_json::to_vec(message).expect("通道消息都可序列化");
        line.push(b'\n');
        self.pending.fetch_add(line.len(), Ordering::AcqRel);
        self.lines.send(line).is_ok()
    }

    pub fn is_open(&self) -> bool {
        !self.lines.is_closed()
    }

    pub fn congested(&self) -> bool {
        self.pending.load(Ordering::Acquire) > CONGESTED
    }

    /// 等到此前的消息全部交给系统，或对端断开。退出前必须等待，否则最后一条消息会丢失。
    pub async fn flushed(&self) {
        let mut queued = self.queued.subscribe();
        while self.pending.load(Ordering::Acquire) > 0 && self.is_open() {
            tokio::select! {
                changed = queued.changed() => if changed.is_err() { return },
                () = self.lines.closed() => return,
            }
        }
    }

    pub async fn closed(&self) {
        self.lines.closed().await;
    }
}

impl Receiver {
    /// 等待读端 EOF，启动完成后仍按原序交付期间收到的消息。半行留在可取消的 `next_line` 中。
    pub(crate) async fn disconnected(&mut self) {
        while let Ok(Some(line)) = self.lines.next_line().await {
            self.buffered.push_back(line);
        }
    }

    /// 下一条可识别的消息。`None` 表示对端已关闭通道。
    pub async fn recv<T: DeserializeOwned>(&mut self) -> Option<T> {
        loop {
            let line = match self.buffered.pop_front() {
                Some(line) => line,
                None => self.lines.next_line().await.ok().flatten()?,
            };
            if let Ok(message) = serde_json::from_str(&line) {
                return Some(message);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};
    use std::io::{BufRead, Write};

    #[tokio::test]
    async fn exchanges_lines_and_reports_a_closed_peer() {
        let ((sender, mut receiver), child) = pair().unwrap();
        let mut child = StdUnixStream::from(child);
        assert!(sender.send(&json!({"type": "sample", "id": 1})));
        sender.flushed().await;
        let mut line = String::new();
        std::io::BufReader::new(child.try_clone().unwrap()).read_line(&mut line).unwrap();
        assert_eq!(line, "{\"type\":\"sample\",\"id\":1}\n");
        child.write_all(b"not json\n{\"type\":\"metrics\"}\n").unwrap();
        assert_eq!(receiver.recv::<Value>().await.unwrap()["type"], "metrics");
        drop(child);
        assert!(receiver.recv::<Value>().await.is_none());
        while sender.send(&json!({})) {
            tokio::task::yield_now().await;
        }
        sender.flushed().await;
        assert!(!sender.is_open());
    }
}
