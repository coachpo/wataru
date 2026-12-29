//! 监听、连接名额与停机信号。

use crate::{
    abort::Abort,
    clock::{Tick, Timer, sleep, within},
    fault::{Fault, Result, errno_name},
    ipc::Receiver,
    listener::address_text,
    log::{DROP_WINDOW, log},
    resolve::{Resolver, literal},
};
use serde_json::{Value, json};
use socket2::{Domain, Protocol, Socket, Type};
use std::{convert::Infallible, future::Future, io, net::SocketAddr, sync::Arc, time::Duration};
use tokio::{
    net::{TcpListener, TcpStream},
    signal::unix::{Signal, SignalKind, signal},
    sync::{OwnedSemaphorePermit, Semaphore},
    task::JoinSet,
};

const BACKLOG: i32 = 511;
/// 描述符耗尽时 accept 会立即反复失败，稍等再试，避免空转占满一个核。
const EXHAUSTED: Duration = Duration::from_millis(50);
/// 名额用满时，新连接最多等这么久。对端看到会话结束就可能立即再连，而归还名额的任务也许还没轮到运行。
const HANDBACK: Duration = Duration::from_millis(100);

/// 受管角色在启动期间失去监管者时返回 `None`。独立角色的通道只用来通知监听结果。
pub async fn startup<T>(
    supervised: bool,
    messages: Option<&mut Receiver>,
    start: impl Future<Output = T>,
) -> Option<T> {
    let Some(parent) = messages.filter(|_| supervised) else { return Some(start.await) };
    tokio::select! {
        biased;
        () = parent.disconnected() => None,
        started = start => Some(started),
    }
}

pub struct Listening {
    pub socket: TcpListener,
    pub address: SocketAddr,
}

impl Listening {
    /// 通知父进程已就绪。监管者、Linux 管理器和测试都以它为准，不解析日志。
    pub fn announcement(&self, host: &str) -> Value {
        json!({
            "type": "listening", "host": host, "port": self.address.port(),
            "boundAddress": address_text(&self.address),
            "boundFamily": if self.address.is_ipv6() { "IPv6" } else { "IPv4" },
        })
    }
}

/// 绑定一个地址。主机名只取首个非链路本地的结果，`::` 同时接收 IPv4。
pub async fn listen(host: &str, port: u16) -> Result<Listening> {
    let mut address = match literal(host) {
        Some(address) => address,
        None => {
            let found = Resolver::new(Duration::ZERO).lookup(host, false, &Abort::new(), None).await?;
            let usable = found.iter().find(|address| match address {
                SocketAddr::V4(_) => true,
                SocketAddr::V6(address) => !address.ip().is_unicast_link_local(),
            });
            *usable.or(found.first()).ok_or_else(|| Fault::new("ENOTFOUND", format!("无法解析监听地址 {host}")))?
        }
    };
    address.set_port(port);
    let bind = || -> io::Result<Listening> {
        let socket = Socket::new(Domain::for_address(address), Type::STREAM, Some(Protocol::TCP))?;
        socket.set_reuse_address(true)?;
        if address.is_ipv6() {
            socket.set_only_v6(false)?;
        }
        socket.bind(&address.into())?;
        socket.listen(BACKLOG)?;
        socket.set_nonblocking(true)?;
        let socket = TcpListener::from_std(socket.into())?;
        // 只取端口：macOS 把 `::ffff:0.0.0.0` 报告成 `::`，照它连接 `::1` 会被拒绝。
        let mut address = address;
        address.set_port(socket.local_addr()?.port());
        Ok(Listening { socket, address })
    };
    bind().map_err(|error| {
        let shown = format!("{}:{port}", address_text(&address));
        let fault = Fault::syscall("listen", &error, shown);
        if fault.is("EADDRINUSE") { fault.with_message(format!("端口 {port} 已被占用")) } else { fault }
    })
}

/// 连接名额。握手中的连接也占名额；会话结束但目标仍在排空时继续占用，直到 `Slot` 释放。
#[derive(Clone)]
pub struct Slots {
    total: usize,
    free: Arc<Semaphore>,
}

pub struct Slot {
    _permit: OwnedSemaphorePermit,
}

impl Slots {
    /// `limit` 为 0 表示不限制。
    pub fn new(limit: usize) -> Self {
        let total = if limit == 0 { Semaphore::MAX_PERMITS } else { limit };
        Self { total, free: Arc::new(Semaphore::new(total)) }
    }

    fn take(&self) -> Option<Slot> {
        self.free.clone().try_acquire_owned().ok().map(|permit| Slot { _permit: permit })
    }

    async fn wait(self) -> Slot {
        Slot { _permit: self.free.acquire_owned().await.expect("名额不会关闭") }
    }

    pub fn used(&self) -> usize {
        self.total - self.free.available_permits()
    }
}

/// 持续接入连接。超额的连接稍等仍没有名额就关闭，并按窗口汇总一行日志。
///
/// `accept` 必须立即返回，会话在自己的任务中运行。
pub async fn serve(
    listening: &Listening,
    slots: &Slots,
    dropped: impl Fn(u64),
    mut accept: impl FnMut(TcpStream, SocketAddr, Slot),
) -> Infallible {
    let mut refused = 0;
    let mut window = None;
    let mut reported: Option<Tick> = None;
    let mut waiting = JoinSet::new();
    loop {
        tokio::select! {
            biased;
            () = expired(&mut window) => {
                log(format_args!("连接数已达上限 {}，{refused} 个新连接被拒绝", slots.total));
                dropped(refused);
                (refused, window) = (0, None);
            }
            Some(waited) = waiting.join_next() => match waited.expect("等待名额的任务不会失败") {
                (Some(slot), stream, peer) => accept(stream, peer, slot),
                (None, ..) => {
                    refused += 1;
                    window.get_or_insert_with(|| Timer::after(DROP_WINDOW));
                }
            },
            accepted = listening.socket.accept() => match accepted {
                Ok((stream, peer)) => match slots.take() {
                    Some(slot) => accept(stream, peer, slot),
                    None => {
                        let slot = within(HANDBACK, slots.clone().wait());
                        waiting.spawn(async move { (slot.await, stream, peer) });
                    }
                },
                // 单次 accept 失败不能中断其他会话。
                Err(error) => {
                    if reported.is_none_or(|at| at.elapsed() >= DROP_WINDOW) {
                        reported = Some(Tick::now());
                        log(format_args!("监听错误 {}（已忽略，继续服务）", code_of(&error)));
                    }
                    sleep(EXHAUSTED).await;
                }
            }
        }
    }
}

async fn expired(timer: &mut Option<Timer>) {
    match timer {
        Some(timer) => timer.expired().await,
        None => std::future::pending().await,
    }
}

fn code_of(error: &io::Error) -> String {
    error.raw_os_error().and_then(errno_name).map_or_else(|| error.to_string(), str::to_owned)
}

/// 停机信号。要在报告就绪之前登记：此后随时可能收到信号，按默认处置会被当成异常退出。
pub struct Signals {
    interrupt: Signal,
    terminate: Signal,
}

impl Signals {
    pub fn watch() -> Self {
        Self {
            interrupt: signal(SignalKind::interrupt()).expect("无法登记 SIGINT"),
            terminate: signal(SignalKind::terminate()).expect("无法登记 SIGTERM"),
        }
    }

    /// 等到需要停机，返回写入日志的原因。`parent` 在父进程通道关闭时完成。
    pub async fn stop_requested(mut self, parent: Option<impl Future<Output = ()>>) -> &'static str {
        let disconnected = async {
            match parent {
                Some(parent) => parent.await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            _ = self.interrupt.recv() => "SIGINT",
            _ = self.terminate.recv() => "SIGTERM",
            () = disconnected => "disconnect",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ipc;
    use std::{io::Write, os::unix::net::UnixStream};
    use tokio::{io::AsyncReadExt, time::timeout};

    #[tokio::test]
    async fn startup_releases_the_listener_when_the_supervisor_leaves_during_lookup() {
        let ((reply, mut inbox), channel) = ipc::pair().unwrap();
        let (supervisor, mut events) = ipc::adopt(channel).unwrap();
        assert!(supervisor.send(&"network"));
        assert_eq!(inbox.recv::<String>().await.unwrap(), "network");

        let start = async {
            let bridge = listen("127.0.0.1", 0).await.unwrap();
            assert!(reply.send(&bridge.address.port()));
            std::future::pending::<()>().await;
            bridge
        };
        let leave = async move {
            let port = events.recv::<u16>().await.unwrap();
            assert!(supervisor.send(&"routes"));
            supervisor.flushed().await;
            drop(supervisor);
            port
        };
        let role = startup(true, Some(&mut inbox), start);
        let (started, port) = timeout(Duration::from_secs(3), async { tokio::join!(role, leave) })
            .await
            .expect("监管者已退出，不能继续等待监听地址解析");
        assert!(started.is_none());
        listen("127.0.0.1", port).await.unwrap();
    }

    #[tokio::test]
    async fn startup_preserves_messages_after_setup_including_an_unfinished_line() {
        let ((_reply, mut inbox), channel) = ipc::pair().unwrap();
        let mut supervisor = UnixStream::from(channel);
        supervisor.write_all(b"\"network\"\n\"routes\"\ninvalid\n\"sample\"\n\"net").unwrap();
        assert_eq!(inbox.recv::<String>().await.unwrap(), "network");
        startup(true, Some(&mut inbox), async {}).await.unwrap();
        supervisor.write_all(b"workChanged\"\n\"probe\"\n").unwrap();
        drop(supervisor);
        for expected in ["routes", "sample", "networkChanged", "probe"] {
            assert_eq!(inbox.recv::<String>().await.unwrap(), expected);
        }
        assert!(inbox.recv::<String>().await.is_none());
    }

    #[tokio::test]
    async fn a_closed_notification_channel_does_not_cancel_standalone_startup() {
        let ((_reply, mut inbox), channel) = ipc::pair().unwrap();
        drop(channel);
        assert!(inbox.recv::<Value>().await.is_none());
        let listening = startup(false, Some(&mut inbox), listen("127.0.0.1", 0)).await.unwrap().unwrap();
        assert_ne!(listening.address.port(), 0);
    }

    #[tokio::test]
    async fn reports_the_port_that_is_taken() {
        let first = listen("127.0.0.1", 0).await.unwrap();
        let port = first.address.port();
        let fault = listen("127.0.0.1", port).await.err().unwrap();
        assert_eq!(fault.code(), "EADDRINUSE");
        assert_eq!(fault.to_string(), format!("端口 {port} 已被占用"));
        let message = first.announcement("127.0.0.1");
        assert_eq!((&message["port"], &message["boundFamily"]), (&json!(port), &json!("IPv4")));
    }

    #[tokio::test]
    async fn scheduling_a_waiter_cannot_extend_the_acceptance_window() {
        let listening = listen("127.0.0.1", 0).await.unwrap();
        let slots = Slots::new(1);
        let held = slots.take().unwrap();
        let mut client = TcpStream::connect(listening.address).await.unwrap();
        let run = serve(&listening, &slots, |_| {}, |_, _, _| panic!("超过归还期限仍接入"));
        tokio::pin!(run);

        // 单线程运行时里唯一的后台任务是等待空位的连接。accept 已完成，还没有调度它。
        let metrics = tokio::runtime::Handle::current().metrics();
        let accepted = async {
            while metrics.num_alive_tasks() == 0 {
                tokio::task::yield_now().await;
            }
        };
        tokio::select! {
            biased;
            _ = &mut run => unreachable!(),
            result = timeout(Duration::from_secs(5), accepted) => result.unwrap(),
        }
        tokio::time::pause();
        tokio::time::advance(HANDBACK * 4 / 5).await;
        // 第 80 毫秒才得以运行，原期限过后再归还名额。
        sleep(HANDBACK / 2).await;
        tokio::time::resume();
        drop(held);
        tokio::select! {
            biased;
            _ = run => unreachable!(),
            read = timeout(Duration::from_secs(5), client.read_u8()) => {
                assert_eq!(read.unwrap().unwrap_err().kind(), io::ErrorKind::UnexpectedEof);
            }
        }
        assert_eq!(slots.used(), 0);
    }

    #[tokio::test]
    async fn refuses_beyond_the_limit_and_recovers_when_a_slot_is_released() {
        let listening = listen("localhost", 0).await.unwrap();
        let slots = Slots::new(1);
        let (held, mut sessions) = tokio::sync::mpsc::unbounded_channel();
        let address = listening.address;
        let run = serve(&listening, &slots, |_| {}, |stream, _, slot| held.send((stream, slot)).unwrap());
        let check = async {
            let _first = TcpStream::connect(address).await.unwrap();
            let session = sessions.recv().await.unwrap();
            let mut refused = TcpStream::connect(address).await.unwrap();
            assert_eq!(refused.read(&mut [0]).await.unwrap(), 0);
            assert_eq!(slots.used(), 1);
            // 紧接着结束的会话而来的连接，不因名额晚一步归还而被拒绝。
            let _third = TcpStream::connect(address).await.unwrap();
            assert!(sessions.try_recv().is_err());
            sleep(HANDBACK / 4).await;
            drop(session);
            sessions.recv().await.unwrap();
        };
        tokio::select! { _ = run => unreachable!(), () = check => {} }
    }
}
