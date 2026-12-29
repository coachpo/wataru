//! 守卫进程：独占一个 cloudflared，父进程以任何方式消失时都负责回收它。
//!
//! 守卫只处理自己创建的这个进程，绝不按名字、端口或外部 PID 文件清理其他连接器。

use super::{
    BROWSER, CONNECT, DENIED, HELPER, LOGIN_FAILED, LOGIN_REQUIRED, REFUSED, TOKEN,
    connector::{self, Line, edge_ready},
    sockets,
};
use crate::{expired, terminate};
use serde::{Deserialize, Serialize};
use std::{fs, future::pending, pin::pin, process::Stdio, time::Duration};
use tokio::{
    io::AsyncReadExt,
    process::{Child, ChildStderr, Command},
    signal::unix::{SignalKind, signal},
};
use wataru_base::clock::{Timer, sleep};
use wataru_process::ipc::{self, Receiver, Sender};

/// SIGTERM 之后留给 cloudflared 的时间。
const STOP_GRACE: Duration = Duration::from_secs(2);
const LISTENER_POLL: Duration = Duration::from_millis(50);
/// 询问连接器状态的间隔。只访问回环，不产生外部流量。
const EDGE_POLL: Duration = Duration::from_secs(2);
/// 连接器专用的空配置，位于它自己的目录里。
const EMPTY_CONFIG: &str = "connector.yml";

/// 让 cloudflared 做什么。写法是守卫的命令行契约。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Mode {
    Forward,
    Login,
    Connector,
}

impl Mode {
    pub fn name(self) -> &'static str {
        match self {
            Self::Forward => "tcp",
            Self::Login => "login",
            Self::Connector => "connector",
        }
    }

    fn parse(name: &str) -> Option<Self> {
        [Self::Forward, Self::Login, Self::Connector].into_iter().find(|mode| mode.name() == name)
    }
}

/// 父进程的请求。通道断开等同于 `Stop`。
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum Request {
    Stop,
    /// 采集外层对端地址。
    Outside(u64),
    /// 交出此刻之前的全部提示，再以同一序号应答。
    Sync(u64),
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum Notice {
    Port(u16),
    Code(String),
    /// 连接器已读取令牌。
    Running,
    /// 连接器是否已连上 Cloudflare，只在变化时报告。
    Edge(bool),
    Sync(u64),
    /// `None` 表示采样失败，与没有连接不同。
    Outside(u64, Option<Vec<String>>),
    /// cloudflared 已经回收，这是最后一条。只有登录成功时没有错误码。
    Done(Option<String>),
}

/// 守卫角色的入口，参数为 `<cloudflared> <主机名> <tcp|login>` 或 `<cloudflared> <令牌文件> connector`。
/// 标准输入必须是父进程建立的通道。
pub fn guard(args: impl IntoIterator<Item = String>) -> ! {
    // 独立的会话和进程组使终端信号不会波及这里；守卫异常死亡时，父进程也能按组号回收 cloudflared。
    // 已经是组长时会失败，此时同样自成一组。
    let _ = rustix::process::setsid();
    let args: Vec<String> = args.into_iter().collect();
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("无法创建守卫运行时");
    runtime.block_on(async {
        let (channel, requests) = ipc::inherited().expect("守卫只能由线路池启动").expect("守卫通道不可用");
        let [helper, subject, mode] = &args[..] else { panic!("守卫参数不完整") };
        let mode = Mode::parse(mode).expect("守卫不认识这种用途");
        let code = supervise(helper, subject, mode, &channel, requests).await;
        channel.send(&Notice::Done(code.map(str::to_owned)));
        // 最后一条没有送达，父进程会当作守卫异常死亡。
        channel.flushed().await;
    });
    std::process::exit(0)
}

/// 启动 cloudflared 并照看到它退出，返回应当报告的错误码。
async fn supervise(
    helper: &str,
    subject: &str,
    mode: Mode,
    channel: &Sender,
    mut requests: Receiver,
) -> Option<&'static str> {
    let mut stopped = signal(SignalKind::terminate()).expect("无法登记 SIGTERM");
    let mut command = Command::new(helper);
    match mode {
        Mode::Login => command.args(["access", "login", "--quiet"]).arg(format!("https://{subject}")),
        // 端口由系统分配，再从它实际持有的套接字读取。
        Mode::Forward => command.args(["access", "tcp", "--hostname", subject, "--url", "127.0.0.1:0"]),
        Mode::Connector => {
            if fs::write(EMPTY_CONFIG, "{}\n").is_err() {
                return Some(HELPER);
            }
            // 停止连接器时出口也在停止，不必等在途的请求。
            command.args(connector::arguments(EMPTY_CONFIG, "1s", subject))
        }
    };
    // 登录成功时标准输出是访问令牌，必须丢弃。
    command.env_remove(ipc::ENV).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::piped());
    let Ok(mut child) = command.spawn() else { return Some(HELPER) };
    let pid = child.id().expect("刚启动的 cloudflared 尚未回收");
    let mut stderr = Stderr::new(child.stderr.take().expect("已接管标准错误"));
    let mut owned = Owned { child, mode, channel, stopping: false, force: None, failure: None, metrics: None };
    let mut listener = pin!(find_listener(pid));
    let mut sample = pin!(sockets::outside(pid));
    let (mut round, mut sampling) = (0, false);
    let (mut connected, mut searching) = (true, mode == Mode::Forward);
    let mut edge = None;
    let status = loop {
        tokio::select! {
            status = owned.child.wait() => break status,
            request = requests.recv(), if connected => match request {
                Some(Request::Sync(number)) => {
                    // 连接被复位和错误日志走两条独立的通道。先交出已经写下的提示，否则上一次的线路错误会被
                    // 用来解释新的失败。
                    owned.report(stderr.drain());
                    channel.send(&Notice::Sync(number));
                }
                Some(Request::Outside(number)) if !owned.stopping && number > round => {
                    // 切网和超时重采时丢弃上一轮查询，不积压 lsof 子进程。
                    sample.set(sockets::outside(pid));
                    (round, sampling) = (number, true);
                }
                Some(Request::Outside(_)) => {}
                Some(Request::Stop) => owned.stop(),
                None => {
                    connected = false;
                    owned.stop();
                }
            },
            _ = stopped.recv() => owned.stop(),
            lines = stderr.read(), if stderr.open => owned.report(lines),
            port = &mut listener, if searching && !owned.stopping => {
                searching = false;
                channel.send(&Notice::Port(port));
            }
            ready = watch_edge(owned.metrics, edge), if !owned.stopping => {
                edge = Some(ready);
                channel.send(&Notice::Edge(ready));
            }
            addresses = &mut sample, if sampling && !owned.stopping => {
                sampling = false;
                channel.send(&Notice::Outside(round, addresses));
            }
            () = expired(&mut owned.force) => {
                owned.force = None;
                let _ = owned.child.start_kill();
            }
        }
    };
    // 进程已经退出，它写下的内容都在管道里。
    owned.report(stderr.finish());
    let failed = !status.is_ok_and(|status| status.success());
    let outcome = if mode == Mode::Login { failed.then_some(LOGIN_FAILED) } else { Some(HELPER) };
    owned.failure.or(outcome)
}

/// 等到连接器的状态与上次报告的不同。询问失败视为没有连上：它可能正在退出。
async fn watch_edge(port: Option<u16>, last: Option<bool>) -> bool {
    let Some(port) = port else { return pending().await };
    loop {
        let ready = edge_ready(port).await.unwrap_or_default();
        if last != Some(ready) {
            return ready;
        }
        sleep(EDGE_POLL).await;
    }
}

async fn find_listener(pid: u32) -> u16 {
    loop {
        if let Some(port) = sockets::listener(pid).await {
            return port;
        }
        sleep(LISTENER_POLL).await;
    }
}

/// 守卫创建的 cloudflared。
struct Owned<'a> {
    child: Child,
    mode: Mode,
    channel: &'a Sender,
    /// 已要求退出，此后不再上报端口、提示和采样。
    stopping: bool,
    force: Option<Timer>,
    /// 登录提前结束的原因，或者连接器不能再重试的原因。
    failure: Option<&'static str>,
    /// 连接器报告状态的端口。
    metrics: Option<u16>,
}

impl Owned<'_> {
    fn stop(&mut self) {
        if !self.stopping {
            self.stopping = true;
            terminate(&self.child);
            self.force = Some(Timer::after(STOP_GRACE));
        }
    }

    fn report(&mut self, lines: Vec<String>) {
        if self.mode == Mode::Connector {
            return lines.iter().filter_map(|line| Line::recognise(line)).for_each(|line| self.connector(line));
        }
        for code in lines.iter().filter_map(|line| diagnose(line)) {
            if self.stopping {
                return;
            }
            if self.mode == Mode::Forward {
                self.channel.send(&Notice::Code(code.to_owned()));
            } else if code == BROWSER || code == DENIED {
                self.failure = Some(code);
                self.stop();
            }
        }
    }

    fn connector(&mut self, line: Line) {
        match line {
            Line::Started => _ = self.channel.send(&Notice::Running),
            Line::Metrics(port) => self.metrics = Some(port),
            // 它打印说明之后自行退出。
            Line::BadToken => self.failure = Some(TOKEN),
            // 也可能只是 Cloudflare 一侧暂时出错，由连接器自己继续重试。
            Line::Unauthorized => _ = self.channel.send(&Notice::Code(REFUSED.to_owned())),
        }
    }
}

/// 把一行日志归为固定分类。日志含有一次性链接，原文不能外传；没有收到提示也不等于已经认证。
fn diagnose(line: &str) -> Option<&'static str> {
    if line.starts_with("A browser window should have opened") {
        return Some(LOGIN_REQUIRED);
    }
    if line.starts_with("Please open the following URL and log in") {
        return Some(BROWSER);
    }
    let line = line.to_ascii_lowercase();
    let word = |c: char| c.is_ascii_alphanumeric() || c == '_';
    let denied = line
        .match_indices("access denied")
        .any(|(start, phrase)| !line[..start].ends_with(word) && !line[start + phrase.len()..].starts_with(word));
    if denied {
        return Some(DENIED);
    }
    line.contains("failed to connect to origin").then_some(CONNECT)
}

/// cloudflared 的标准错误，按行交出。
struct Stderr {
    pipe: ChildStderr,
    /// 与管道容量相同，一次读取就能取走已经到达的全部内容。
    chunk: Vec<u8>,
    /// 尚未结束的一行。
    partial: Vec<u8>,
    open: bool,
}

impl Stderr {
    fn new(pipe: ChildStderr) -> Self {
        Self { pipe, chunk: vec![0; 64 * 1024], partial: Vec::new(), open: true }
    }

    /// 等到新内容，交出其中完整的行。取消安全。
    async fn read(&mut self) -> Vec<String> {
        let count = self.pipe.read(&mut self.chunk).await.unwrap_or(0);
        self.open = count > 0;
        self.split(count)
    }

    /// 交出此刻已经到达的行，不等待。运行时可能还没有收到就绪通知，因此直接读取管道。
    fn drain(&mut self) -> Vec<String> {
        let count = rustix::io::read(&self.pipe, &mut self.chunk[..]).unwrap_or(0);
        self.split(count)
    }

    /// 进程退出后交出余下的内容，包括没有换行的最后一行。
    fn finish(mut self) -> Vec<String> {
        let mut lines = self.drain();
        lines.push(String::from_utf8_lossy(&self.partial).into_owned());
        lines
    }

    fn split(&mut self, count: usize) -> Vec<String> {
        let ends = |byte: &u8| matches!(byte, b'\n' | b'\r');
        self.partial.extend_from_slice(&self.chunk[..count]);
        let Some(end) = self.partial.iter().rposition(ends) else { return Vec::new() };
        let lines = self.partial[..end].split(ends).map(|line| String::from_utf8_lossy(line).into_owned()).collect();
        self.partial.drain(..=end);
        lines
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sorts_output_into_fixed_classes() {
        for (line, code) in [
            ("A browser window should have opened at the following URL:", Some(LOGIN_REQUIRED)),
            ("Please open the following URL and log in with your Cloudflare account:", Some(BROWSER)),
            ("2026-12-25T00:00:00Z ERR Access Denied. error=\"403\"", Some(DENIED)),
            ("access denied", Some(DENIED)),
            ("ERR Failed to connect to origin error=\"dial tcp: lookup exit.example.test\"", Some(CONNECT)),
            // 前两类只认行首，其他位置可能只是引用。
            ("INF A browser window should have opened", None),
            ("INF Please open the following URL and log in", None),
            ("access denieds, inaccess denied, _access denied", None),
            ("inaccess denied; access denied", Some(DENIED)),
            ("https://access.example.test/private-onetime-link", None),
            ("INF Start Websocket listener host=127.0.0.1:0", None),
            ("", None),
        ] {
            assert_eq!(diagnose(line), code, "{line}");
        }
    }

    #[tokio::test]
    async fn joins_lines_that_arrive_in_pieces() {
        use tokio::io::AsyncWriteExt;
        let mut command = Command::new("/bin/sh");
        command.args(["-c", "exec cat >&2"]).stdin(Stdio::piped()).stderr(Stdio::piped());
        let mut child = command.spawn().unwrap();
        let (mut input, mut output) = (child.stdin.take().unwrap(), Stderr::new(child.stderr.take().unwrap()));
        input.write_all(b"first\r\nERR Access de").await.unwrap();
        assert_eq!(output.read().await, ["first", ""]);
        input.write_all(b"nied\nlast").await.unwrap();
        assert_eq!(output.read().await, ["ERR Access denied"]);
        drop(input);
        child.wait().await.unwrap();
        assert_eq!(output.finish(), ["last"]);
    }
}
