//! 产品进程。以命令行方式启动，与用户的用法相同。

use crate::{
    HOST, fixture, soon,
    stats::{Resources, connections},
};
use std::{
    env,
    os::unix::process::ExitStatusExt,
    path::PathBuf,
    process::{ExitStatus, Stdio},
    sync::{Arc, Mutex},
};
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    process::{Child, Command},
    sync::watch,
    task::JoinHandle,
};

/// 保留的日志长度，只用于失败说明。
const KEPT: usize = 8 * 1024;

pub struct Role {
    child: Child,
    pub port: u16,
    log: Arc<Mutex<String>>,
    output: JoinHandle<ExitTunnels>,
}

/// 专用出口的整段输出。只保留计数，不依赖用来说明失败的日志尾部。
#[derive(Default, Debug, PartialEq, Eq)]
struct ExitTunnels {
    opened: usize,
    interrupted: usize,
    skipped: bool,
}

impl ExitTunnels {
    fn record(&mut self, line: &str) {
        if line.contains("中断 [出口]") {
            self.interrupted += 1;
        } else if line.contains("日志输出恢复，背压期间跳过") {
            self.skipped = true;
        } else if line.contains(" 隧道 ") && line.contains(" → ") {
            self.opened += 1;
        }
    }
}

/// 被测内核，由启动两个角色的命令确定。
#[derive(Clone)]
pub struct Core {
    client: Vec<String>,
    server: Vec<String>,
}

impl Core {
    pub fn new(program: &str) -> Self {
        let role = |name: &str| vec![program.to_owned(), name.to_owned()];
        Self { client: role("client"), server: role("server") }
    }

    /// 默认是 `WATARU_CORE` 指向的内核。`WATARU_LAB_CLIENT` 与 `WATARU_LAB_SERVER` 可以换成
    /// 其他版本的启动命令，用于同环境对照。
    pub fn from_env() -> Self {
        let words = |name| env::var(name).ok().map(|line| line.split_whitespace().map(str::to_owned).collect());
        let core = env::var("WATARU_CORE").map(|program| Self::new(&program));
        let given = |name, role: fn(&Self) -> &Vec<String>| {
            words(name).unwrap_or_else(|| role(core.as_ref().expect("需要 WATARU_CORE")).clone())
        };
        Self {
            client: given("WATARU_LAB_CLIENT", |core| &core.client),
            server: given("WATARU_LAB_SERVER", |core| &core.server),
        }
    }

    /// 使用夹具证书的出口。`port` 为 0 时由系统分配。
    pub async fn exit(&self, host: &str, port: u16, extra: &[String]) -> Role {
        let (cert, key) = (fixture::path("tls-server.pem"), fixture::path("tls-server-key.pem"));
        let port = port.to_string();
        let args = ["--host", host, "--port", &port, "--cert-file", &cert, "--key-file", &key];
        Role::start(&self.server, &[&args.map(str::to_owned)[..], extra].concat()).await
    }

    /// 全部交给 `server` 端口的入口。
    pub async fn entry(&self, server: u16, port: u16, extra: &[String]) -> Role {
        let (server, port, ca) = (format!("{HOST}:{server}"), port.to_string(), fixture::path("tls-ca.pem"));
        let args =
            ["--host", HOST, "--port", &port, "--server", &server, "--ca-file", &ca, "--server-name", fixture::NAME];
        Role::start(&self.client, &[&args.map(str::to_owned)[..], extra].concat()).await
    }
}

impl Role {
    /// 启动并等到监听成功。
    pub async fn start(program: &[String], args: &[String]) -> Self {
        let mut child = Command::new(&program[0])
            .args(&program[1..])
            .args(args)
            .env_clear()
            .envs([("PATH", "/usr/bin:/bin"), ("TUNNEL_TOKEN", fixture::TOKEN)])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap_or_else(|error| panic!("{program:?}: {error}"));
        let log = Arc::new(Mutex::new(String::new()));
        let (found, mut listening) = watch::channel(None);
        let mut lines = BufReader::new(child.stdout.take().expect("已接管标准输出")).lines();
        let kept = log.clone();
        // 一直读到进程结束，不让它的日志管道写满。
        let output = tokio::spawn(async move {
            let mut tunnels = ExitTunnels::default();
            while let Some(line) = lines.next_line().await.expect("读取进程输出") {
                tunnels.record(&line);
                if let Some(port) = listening_port(&line) {
                    found.send_replace(Some(port));
                }
                let mut log = kept.lock().expect("日志锁");
                log.push_str(&line);
                log.push('\n');
                let excess = log.len().saturating_sub(KEPT);
                let cut = log.ceil_char_boundary(excess);
                log.drain(..cut);
            }
            tunnels
        });
        let port = soon(listening.wait_for(Option::is_some)).await.map(|port| port.expect("刚核对过"));
        let port = port.unwrap_or_else(|_| panic!("{program:?} 未能监听：{}", log.lock().expect("日志锁")));
        Self { child, port, log, output }
    }

    pub fn pid(&self) -> u32 {
        self.child.id().expect("进程仍在运行")
    }

    pub fn resources(&self) -> Resources {
        Resources::of(self.pid())
    }

    pub fn connections(&self) -> usize {
        connections(self.pid())
    }

    /// 最近的日志。
    pub fn log(&self) -> String {
        self.log.lock().expect("日志锁").clone()
    }

    /// 要求正常退出并等待。
    pub async fn stop(&mut self) -> ExitStatus {
        if let Some(pid) = self.child.id() {
            let pid = rustix::process::Pid::from_raw(pid.cast_signed()).expect("PID 为正");
            let _ = rustix::process::kill_process(pid, rustix::process::Signal::TERM);
        }
        self.wait().await
    }

    /// 在连接排空后停止只允许单一 TCP 目标的出口，读到 EOF 再核对建链数、中断和日志缺口。
    pub async fn stop_after_tunnels(mut self, opened: usize) {
        assert!(self.stop().await.success(), "出口异常退出：{}", self.log());
        let observed = soon(&mut self.output).await.expect("出口输出");
        assert_eq!(observed, ExitTunnels { opened, ..ExitTunnels::default() }, "{}", self.log());
    }

    /// 强制结束进程并确认退出原因。
    pub async fn kill(&mut self) {
        self.start_kill();
        self.wait_killed().await;
    }

    /// 同步发出强制终止信号。会话可能先于进程等待结束，调用方另用 wait_killed 核对退出原因。
    pub fn start_kill(&mut self) {
        self.child.start_kill().expect("结束子进程");
    }

    /// 进程提前退出或因其他信号终止，不能证明强制终止生效。
    pub async fn wait_killed(&mut self) {
        let status = self.wait().await;
        assert_eq!(status.signal(), Some(libc::SIGKILL), "{status}：{}", self.log());
    }

    async fn wait(&mut self) -> ExitStatus {
        soon(self.child.wait()).await.expect("等待子进程")
    }
}

/// 进程正在运行的程序。进程已经离开时没有结果。
pub fn program(pid: u32) -> Option<PathBuf> {
    #[cfg(target_os = "linux")]
    return std::fs::read_link(format!("/proc/{pid}/exe")).ok();
    #[cfg(target_os = "macos")]
    {
        use std::os::unix::ffi::OsStringExt;
        let mut path = vec![0_u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
        // SAFETY: 缓冲区有效，长度与它一致。
        let length = unsafe { libc::proc_pidpath(pid.cast_signed(), path.as_mut_ptr().cast(), path.len() as u32) };
        path.truncate(usize::try_from(length).ok().filter(|length| *length > 0)?);
        Some(std::ffi::OsString::from_vec(path).into())
    }
}

/// 从 `… 已监听 127.0.0.1:1234（…` 中取出实际端口。
fn listening_port(line: &str) -> Option<u16> {
    let (_, rest) = line.split_once("已监听 ")?;
    let address = rest.split(|c: char| c.is_whitespace() || c == '（').next()?;
    address.rsplit_once(':')?.1.parse().ok()
}
