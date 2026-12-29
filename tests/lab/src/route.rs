//! 入口与出口之间不解 TLS 的转发段，用来制造断开、断流和限速。

use crate::{
    HOST, PATIENCE,
    role::{Core, Role},
    until,
};
use socket2::SockRef;
use std::{
    io,
    net::{Shutdown, SocketAddr},
    sync::{
        Arc,
        atomic::{AtomicU8, AtomicUsize, Ordering::Relaxed},
    },
    time::Duration,
};
use tokio::{
    net::{TcpListener, TcpStream},
    sync::watch,
    task::JoinHandle,
    time::sleep,
};

/// 数据方向，从应用看。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Direction {
    Out = 1,
    In = 2,
}

impl Direction {
    fn active(self, mask: &AtomicU8) -> bool {
        mask.load(Relaxed) & self as u8 != 0
    }

    fn reverse(self) -> Self {
        match self {
            Self::Out => Self::In,
            Self::In => Self::Out,
        }
    }

    fn hidden(self, shared: &Shared, closed: &AtomicU8) -> bool {
        self.active(closed) || self.active(&shared.unclosed) || self.active(&shared.swallowed)
    }
}

#[derive(Default)]
struct Shared {
    connections: AtomicUsize,
    swallowed: AtomicU8,
    slowed: AtomicU8,
    unclosed: AtomicU8,
    lost: AtomicUsize,
    hidden: AtomicUsize,
}

/// 一段转发，丢弃时停止接入。
pub struct Hop {
    pub port: u16,
    shared: Arc<Shared>,
    /// 递增一次即复位当时的全部连接。
    cut: watch::Sender<u64>,
    task: JoinHandle<()>,
}

impl Hop {
    /// 转发到本机的 `target` 端口。`port` 为 0 时由系统分配。
    pub async fn start(target: u16, port: u16) -> Self {
        Self::between(address(HOST, port), address(HOST, target)).await
    }

    pub async fn between(listen: SocketAddr, target: SocketAddr) -> Self {
        let listener = TcpListener::bind(listen).await.expect("监听转发端口");
        let port = listener.local_addr().expect("已监听").port();
        let shared = Arc::new(Shared::default());
        let cut = watch::channel(0).0;
        let (state, cuts) = (shared.clone(), cut.clone());
        let task = tokio::spawn(async move {
            while let Ok((near, _)) = listener.accept().await {
                let (state, mut cuts) = (state.clone(), cuts.subscribe());
                state.connections.fetch_add(1, Relaxed);
                tokio::spawn(async move {
                    let _ = connect(near, target, &state, &mut cuts).await;
                    state.connections.fetch_sub(1, Relaxed);
                });
            }
        });
        Self { port, shared, cut, task }
    }

    pub fn connections(&self) -> usize {
        self.shared.connections.load(Relaxed)
    }

    /// 复位现有连接，仍接受新连接。
    pub fn sever(&self) {
        self.cut.send_modify(|count| *count += 1);
    }

    /// 端口消失，现有连接复位。
    pub async fn close(&self) {
        self.task.abort();
        self.sever();
        until("转发连接释放", PATIENCE, || self.connections() == 0).await;
    }

    /// 静默吞掉这些方向的数据和 FIN，两端只能靠自己发现。丢过数据的连接不会再恢复，之后的新连接不受影响。
    pub fn swallow(&self, directions: &[Direction]) {
        self.shared.swallowed.store(mask(directions), Relaxed);
    }

    /// 数据照常转发，但不传播这些方向的 FIN 和复位，与 UU 映射相同。
    pub fn hide_closing(&self, directions: &[Direction]) {
        self.shared.unclosed.store(mask(directions), Relaxed);
    }

    /// 至今未向另一端传播的 FIN 或复位次数。
    pub fn hidden_closes(&self) -> usize {
        self.shared.hidden.load(Relaxed)
    }

    /// 至今吞掉的字节数。
    pub fn lost(&self) -> usize {
        self.shared.lost.load(Relaxed)
    }

    /// 每 100 毫秒只转发一段。
    pub fn slow(&self, directions: &[Direction]) {
        self.shared.slowed.store(mask(directions), Relaxed);
    }
}

impl Drop for Hop {
    fn drop(&mut self) {
        self.task.abort();
        self.sever();
    }
}

pub fn address(host: &str, port: u16) -> SocketAddr {
    SocketAddr::new(host.parse().expect("IP 地址"), port)
}

fn mask(directions: &[Direction]) -> u8 {
    directions.iter().fold(0, |mask, direction| mask | *direction as u8)
}

async fn connect(
    near: TcpStream,
    target: SocketAddr,
    shared: &Shared,
    cuts: &mut watch::Receiver<u64>,
) -> io::Result<()> {
    let far = TcpStream::connect(target).await?;
    for stream in [&near, &far] {
        stream.set_nodelay(true)?;
    }
    let carrying = async {
        let closed = AtomicU8::default();
        tokio::try_join!(
            carry(&near, &far, Direction::Out, shared, &closed),
            carry(&far, &near, Direction::In, shared, &closed)
        )
    };
    tokio::select! {
        result = carrying => result.map(|_| ()),
        _ = cuts.changed() => {
            for stream in [&near, &far] {
                SockRef::from(stream).set_linger(Some(Duration::ZERO))?;
            }
            Ok(())
        }
    }
}

async fn carry(
    from: &TcpStream,
    to: &TcpStream,
    direction: Direction,
    shared: &Shared,
    closed: &AtomicU8,
) -> io::Result<()> {
    let reverse = direction.reverse();
    let mut buffer = vec![0; 64 * 1024];
    let mut broken = false;
    loop {
        from.readable().await?;
        let count = match from.try_read(&mut buffer) {
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => continue,
            Err(_) if broken || direction.hidden(shared, closed) => 0,
            other => other?,
        };
        broken |= direction.active(&shared.swallowed);
        if count == 0 {
            // 隐藏关闭时只结束发来关闭的这一段。另一段继续读空，直到它自己关闭。
            let hidden = broken || direction.hidden(shared, closed);
            if hidden {
                closed.fetch_or(direction as u8, Relaxed);
                shared.hidden.fetch_add(1, Relaxed);
            }
            let _ = SockRef::from(if hidden { from } else { to }).shutdown(Shutdown::Write);
            return Ok(());
        }
        let mut data = &buffer[..count];
        while !data.is_empty() && !broken && !reverse.active(closed) {
            to.writable().await?;
            match to.try_write(data) {
                Ok(count) => data = &data[count..],
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                // 复位可能先被写侧察觉，或等待可写期间另一方向刚刚结束。
                Err(_) if reverse.hidden(shared, closed) => {
                    closed.fetch_or(reverse as u8, Relaxed);
                }
                Err(error) => return Err(error),
            }
        }
        if !data.is_empty() {
            shared.lost.fetch_add(data.len(), Relaxed);
        }
        if direction.active(&shared.slowed) {
            sleep(Duration::from_millis(100)).await;
        }
    }
}

/// 用户部署外层转发的两种形态。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Model {
    /// 两台设备上各有一个转发器。
    Double,
    /// 一个直接到达出口的映射端口。
    Mapped,
}

impl Model {
    pub const ALL: [Self; 2] = [Self::Double, Self::Mapped];

    /// 命令行、报告和文档中的代号。
    pub fn name(self) -> &'static str {
        match self {
            Self::Double => "A",
            Self::Mapped => "B",
        }
    }
}

#[derive(Clone, Copy)]
pub struct Limits {
    pub connect: Duration,
    pub heartbeat: Duration,
    pub stall: Duration,
    pub connections: usize,
}

impl Limits {
    fn args(&self) -> Vec<String> {
        let millis = |limit: Duration| limit.as_millis().to_string();
        [
            ("--connect-timeout", millis(self.connect)),
            ("--heartbeat-timeout", millis(self.heartbeat)),
            ("--stall-timeout", millis(self.stall)),
            ("--max-connections", self.connections.to_string()),
        ]
        .into_iter()
        .flat_map(|(flag, value)| [flag.to_owned(), value])
        .collect()
    }
}

/// 一条完整链路：入口进程、转发段和出口进程。
pub struct Route {
    pub client: Role,
    pub exit: Role,
    /// 从出口一侧开始排列。
    pub hops: Vec<Hop>,
    core: Core,
    limits: Limits,
    client_args: Vec<String>,
}

impl Route {
    pub async fn start(core: Core, model: Model, limits: Limits, client_args: &[String]) -> Self {
        let exit = core.exit(HOST, 0, &limits.args()).await;
        let mut hops = vec![Hop::start(exit.port, 0).await];
        if model == Model::Double {
            hops.push(Hop::start(hops[0].port, 0).await);
        }
        let client_args = [limits.args(), client_args.to_vec()].concat();
        let client = core.entry(hops.last().expect("至少一段").port, 0, &client_args).await;
        Self { client, exit, hops, core, limits, client_args }
    }

    /// 应用使用的本地端口。
    pub fn proxy(&self) -> u16 {
        self.client.port
    }

    /// 在原端口上恢复一段已关闭的转发。
    pub async fn restore(&mut self, index: usize) {
        let target = if index == 0 { self.exit.port } else { self.hops[index - 1].port };
        self.hops[index] = Hop::start(target, self.hops[index].port).await;
    }

    pub async fn restart_exit(&mut self) {
        self.exit = self.core.exit(HOST, self.exit.port, &self.limits.args()).await;
    }

    pub async fn restart_client(&mut self) {
        let server = self.hops.last().expect("至少一段").port;
        self.client = self.core.entry(server, self.client.port, &self.client_args).await;
    }

    pub fn connections(&self) -> usize {
        self.hops.iter().map(Hop::connections).sum()
    }

    pub async fn drained(&self) {
        until("转发连接全部释放", PATIENCE, || self.connections() == 0).await;
    }

    pub async fn stop(mut self) {
        assert!(self.client.stop().await.success(), "入口异常退出：{}", self.client.log());
        assert!(self.exit.stop().await.success(), "出口异常退出：{}", self.exit.log());
    }
}
