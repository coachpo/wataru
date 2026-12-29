//! 内置 cloudflared：离线预检、Access 登录，以及经守卫进程运行的本地转发和出口连接器。
//!
//! cloudflared 不监视标准输入，监管者被强制结束后仍会继续监听，因此每个实例都由一个守卫进程独占。
//! 它的输出可能含有一次性登录链接，守卫只上报固定分类，原文不离开守卫。

pub mod connector;
mod guard;
mod sockets;

pub use guard::guard;

use crate::{Event, Exit, Program, SHUTDOWN, expired, log_refusal};
use guard::{Mode, Notice, Request};
use rustix::fs::{Access as Permission, access};
use rustix::{
    io::Errno,
    process::{Pid, Signal, kill_process_group},
};
use serde::Deserialize;
use std::{
    fs, io,
    os::unix::fs::DirBuilderExt,
    path::Path,
    process::Stdio,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};
use tokio::{
    process::{Child, Command},
    sync::{Mutex, mpsc, watch},
};
use wataru_base::{
    Abort, Fault, Result,
    addr::is_ip,
    clock::{Timer, sleep, within},
};
use wataru_process::ipc::{self, Receiver, Sender};

pub(crate) const HELPER: &str = "ERR_CLOUDFLARE_HELPER";
pub(crate) const LOGIN_REQUIRED: &str = "ERR_CLOUDFLARE_LOGIN_REQUIRED";
pub(crate) const BROWSER: &str = "ERR_CLOUDFLARE_BROWSER";
pub(crate) const DENIED: &str = "ERR_CLOUDFLARE_DENIED";
pub(crate) const CONNECT: &str = "ERR_CLOUDFLARE_CONNECT";
const LOGIN_FAILED: &str = "ERR_CLOUDFLARE_LOGIN_FAILED";
/// 连接器令牌无效，更换之前重试没有意义。
pub(crate) const TOKEN: &str = "ERR_CLOUDFLARE_TOKEN";
/// Cloudflare 不接受连接器令牌：隧道已删除，或令牌已经轮换。
const REFUSED: &str = "ERR_CLOUDFLARE_REFUSED";
/// 连接器还没有到 Cloudflare 的连接。
pub(crate) const EDGE: &str = "ERR_CLOUDFLARE_EDGE";
/// 不能确认守卫创建的进程已经全部回收。
const CLEANUP: &str = "ERR_CLOUDFLARE_CLEANUP";

const VERSION_LIMIT: Duration = Duration::from_secs(5);
const LOGIN_LIMIT: Duration = Duration::from_secs(305);
const SYNC_LIMIT: Duration = Duration::from_secs(1);
/// 等系统回收整个进程组的期限。被 SIGKILL 的进程通常立即消失，只有系统极度繁忙时才需要这么久。
const RECLAIM_LIMIT: Duration = Duration::from_secs(10);
const RECLAIM_POLL: Duration = Duration::from_millis(20);

/// 经 Cloudflare 到达出口的一条线路。
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Access {
    #[serde(default)]
    pub helper: String,
    /// Access 会话所在的目录，与用户自装的 cloudflared 分开。
    #[serde(default)]
    pub state_dir: String,
    pub hostname: String,
}

/// 出口一侧的连接器。隧道和主机名在 Cloudflare 一侧配置，这里只有它的令牌。
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Connector {
    pub helper: String,
    /// 连接器自己的目录，不与入口的 Access 会话共用。
    pub state_dir: String,
    /// 连接器令牌的文件，绝对路径。它与隧道客户端凭据无关。
    pub token_file: String,
}

/// 主机名必须是普通 DNS 名称；不接受协议、端口、路径和地址。
fn validate(config: &Access) -> Result<()> {
    let hostname = &config.hostname;
    let is_label = |label: &str| {
        (1..=63).contains(&label.len())
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
    };
    if hostname.len() > 253 || is_ip(hostname) || !hostname.contains('.') || !hostname.split('.').all(is_label) {
        let message = "请填写 Cloudflare Tunnel 主机名，不带协议、端口或路径。";
        return Err(Fault::new("ERR_CONFIG", message).with_field("hostname"));
    }
    if !Path::new(&config.helper).is_absolute() || !Path::new(&config.state_dir).is_absolute() {
        return Err(Fault::new(HELPER, "缺少内置 cloudflared 或独立的 Access 状态目录。"));
    }
    Ok(())
}

/// cloudflared 自己也认代理变量和 `TUNNEL_*` 凭据，不能把它们带进去；HOME 使 Access 会话与用户自装的
/// cloudflared 分开。
fn environment(state_dir: &str) -> [(&'static str, &str); 3] {
    [("PATH", "/usr/bin:/bin"), ("LANG", "en_US.UTF-8"), ("HOME", state_dir)]
}

/// 离线预检。不会连接 Cloudflare、读取用户的 Access 令牌或打开浏览器。
pub async fn check(config: &Access) -> Result<()> {
    validate(config)?;
    check_helper(&config.helper, &config.state_dir).await
}

/// 连接器的离线预检。不解析令牌内容，格式错误由连接器启动时自己报告。
pub async fn check_connector(connector: &Connector) -> Result<()> {
    let Connector { helper, state_dir, token_file } = connector;
    let refused = |message| Err(Fault::new("ERR_CONFIG", message).with_field("connectorToken"));
    if !Path::new(token_file).is_absolute() || access(token_file.as_str(), Permission::READ_OK).is_err() {
        return refused("无法读取 Cloudflare 连接器令牌，请重新选择文件。");
    }
    if !fs::metadata(token_file).is_ok_and(|info| info.is_file() && info.len() > 0) {
        return refused("Cloudflare 连接器令牌文件为空或不是普通文件。");
    }
    if !Path::new(helper).is_absolute() || !Path::new(state_dir).is_absolute() {
        return Err(Fault::new(HELPER, "缺少内置 cloudflared 或连接器的独立目录。"));
    }
    check_helper(helper, state_dir).await
}

async fn check_helper(helper: &str, state_dir: &str) -> Result<()> {
    let mut command = Command::new(helper);
    command.arg("--version").env_clear().envs(environment(state_dir)).stdin(Stdio::null()).kill_on_drop(true);
    match within(VERSION_LIMIT, command.output()).await {
        Some(Ok(output)) if output.status.success() && is_version(&String::from_utf8_lossy(&output.stdout)) => Ok(()),
        _ => Err(Fault::new(HELPER, "内置 cloudflared 无法运行，请重新安装应用。")),
    }
}

/// 形如 `cloudflared version 2026.12.2 (built …)`。
fn is_version(output: &str) -> bool {
    let digits = |text: &str| !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit());
    let Some(version) = output.strip_prefix("cloudflared version ") else { return false };
    let mut parts = version.splitn(3, '.');
    let (Some(year), Some(month), Some(rest)) = (parts.next(), parts.next(), parts.next()) else { return false };
    let patch = rest.split(|c: char| !c.is_ascii_alphanumeric() && c != '_').next().unwrap_or_default();
    year.len() == 4 && digits(year) && digits(month) && digits(patch)
}

/// 主动验证或刷新 Access 会话，cloudflared 退出后才返回。成功不代表 Tunnel 路由、TLS 或出口认证已经通过。
pub async fn login(guard: &Program, config: &Access, signal: &Abort) -> Result<()> {
    let cancelled = || Fault::aborted("操作已取消。");
    if signal.is_aborted() {
        return Err(cancelled());
    }
    validate(config)?;
    prepare(&config.state_dir)?;
    let start = Session::start(guard, &config.helper, &config.state_dir, &config.hostname, Mode::Login);
    let mut session = start.map_err(|_| unavailable())?;
    let mut deadline = Some(Timer::after(LOGIN_LIMIT));
    let (mut stopping, mut overdue) = (false, false);
    let code = loop {
        let stop = tokio::select! {
            event = session.next() => {
                if let Event::Exited(exit) = event {
                    break exit.code;
                }
                false
            }
            _ = signal.aborted(), if !stopping => true,
            () = expired(&mut deadline) => {
                deadline = None;
                if stopping {
                    session.kill();
                } else {
                    overdue = true;
                }
                !stopping
            }
        };
        if stop {
            stopping = true;
            session.stop();
            deadline = Some(Timer::after(SHUTDOWN));
        }
    };
    if signal.is_aborted() {
        return Err(cancelled());
    }
    if overdue {
        return Err(Fault::new("ERR_CLOUDFLARE_LOGIN_TIMEOUT", "Cloudflare Access 登录超时，请重试。"));
    }
    match code {
        None => Ok(()),
        Some(code) if code == BROWSER => Err(Fault::new(code, "无法打开浏览器，请检查默认浏览器后重试。")),
        Some(code) => Err(Fault::new(code, "Cloudflare Access 验证失败，请检查应用主机名和访问策略后重新登录。")),
    }
}

fn unavailable() -> Fault {
    Fault::new(HELPER, "无法启动内置 cloudflared。")
}

fn prepare(state_dir: &str) -> Result<()> {
    fs::DirBuilder::new().recursive(true).mode(0o700).create(state_dir).map_err(|_| unavailable())
}

/// 一个守卫进程的共享句柄。
pub(crate) struct Link {
    channel: Sender,
    syncs: AtomicU64,
    synced: watch::Receiver<u64>,
    /// 同一时刻只有一次采样。切网时旧的查询可能尚未返回，新网络不能复用它的结果，也不并行启动多份探测。
    samples: Mutex<mpsc::UnboundedReceiver<Option<Vec<String>>>>,
}

impl Link {
    /// 确认守卫已经交出此刻之前的全部提示。守卫没有及时应答时返回 false。
    pub async fn synchronize(&self) -> bool {
        let number = self.syncs.fetch_add(1, Ordering::Relaxed) + 1;
        self.channel.send(&Request::Sync(number));
        let mut synced = self.synced.clone();
        let answer = async { synced.wait_for(|seen| *seen >= number).await.is_ok() };
        within(SYNC_LIMIT, answer).await == Some(true)
    }

    /// cloudflared 此刻的外层对端地址。`None` 表示采样失败或守卫已经退出，与没有连接不同。
    ///
    /// 应答不带标识，中途放弃等待会使下一次取到这一次的结果，因此必须等到返回。
    pub async fn outside(&self) -> Option<Vec<String>> {
        let mut samples = self.samples.lock().await;
        self.channel.send(&Request::Outside);
        samples.recv().await.flatten()
    }
}

/// 把守卫的应答交给等待者。
struct Replies {
    synced: watch::Sender<u64>,
    samples: mpsc::UnboundedSender<Option<Vec<String>>>,
}

/// 一个守卫进程。丢弃它和它的句柄会断开通道，守卫随即回收 cloudflared。
pub(crate) struct Session {
    guard: Child,
    /// 守卫自成一组，组号就是它的进程号。
    group: Pid,
    inbox: Receiver,
    link: Arc<Link>,
    /// 通道断开后为 `None`，等待者不必等到整组回收。
    replies: Option<Replies>,
    /// 守卫确认 cloudflared 已回收后报告的结果，或者由本进程回收的结果。
    exit: Option<Exit>,
}

impl Session {
    /// 启动本地转发。配置有误时重试也不会成功。
    pub fn forward(program: &Program, config: &Access) -> Result<Self, Exit> {
        let Access { helper, state_dir, hostname } = config;
        let prepared = validate(config).and_then(|()| prepare(state_dir));
        prepared.map_err(|fault| Exit::fatal(fault.code()))?;
        Self::spawn(program, helper, state_dir, hostname, Mode::Forward)
    }

    /// 启动出口连接器。
    pub fn connect(program: &Program, config: &Connector) -> Result<Self, Exit> {
        let Connector { helper, state_dir, token_file } = config;
        prepare(state_dir).map_err(|fault| Exit::fatal(fault.code()))?;
        Self::spawn(program, helper, state_dir, token_file, Mode::Connector)
    }

    fn spawn(program: &Program, helper: &str, state_dir: &str, subject: &str, mode: Mode) -> Result<Self, Exit> {
        Self::start(program, helper, state_dir, subject, mode).map_err(|error| {
            log_refusal("Cloudflare", &program.path, &error);
            Exit::new(HELPER)
        })
    }

    /// `subject` 是主机名，或者连接器的令牌文件。
    fn start(program: &Program, helper: &str, state_dir: &str, subject: &str, mode: Mode) -> io::Result<Self> {
        let ((channel, inbox), stdin) = ipc::pair()?;
        let guard = Command::new(&program.path)
            .args(&program.args)
            .args([helper, subject, mode.name()])
            .env_clear()
            .envs(environment(state_dir))
            .env(ipc::ENV, "stdin")
            .current_dir(state_dir)
            .stdin(stdin)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
        let group = guard.id().and_then(|id| Pid::from_raw(id as i32)).expect("刚启动的守卫尚未回收");
        let (synced, seen) = watch::channel(0);
        let (samples, received) = mpsc::unbounded_channel();
        let link = Link { channel, syncs: AtomicU64::new(0), synced: seen, samples: Mutex::new(received) };
        let replies = Some(Replies { synced, samples });
        Ok(Self { guard, group, inbox, link: Arc::new(link), replies, exit: None })
    }

    pub fn link(&self) -> Arc<Link> {
        self.link.clone()
    }

    /// 下一次变化，或者守卫和它创建的进程都已经退出。取消安全。
    pub async fn next(&mut self) -> Event {
        while let Some(replies) = &self.replies {
            match self.inbox.recv().await {
                Some(Notice::Port(port)) => return Event::Port(port),
                Some(Notice::Code(code)) => return Event::Code(code),
                Some(Notice::Running) => return Event::Running,
                Some(Notice::Edge(ready)) => return Event::Edge(ready),
                Some(Notice::Sync(number)) => replies.synced.send_modify(|seen| *seen = number.max(*seen)),
                Some(Notice::Outside(addresses)) => {
                    let _ = replies.samples.send(addresses);
                }
                Some(Notice::Done(code)) => {
                    let fatal = code.as_deref() == Some(TOKEN);
                    self.exit = Some(Exit { code, fatal });
                }
                None => self.replies = None,
            }
        }
        if self.exit.is_none() {
            let reclaimed = self.reclaim().await;
            self.exit = Some(if reclaimed { Exit::new(HELPER) } else { Exit::fatal(CLEANUP) });
        }
        let _ = self.guard.wait().await;
        Event::Exited(self.exit.take().expect("已经得到退出原因"))
    }

    /// 要求守卫回收 cloudflared 并退出。
    pub fn stop(&self) {
        self.link.channel.send(&Request::Stop);
    }

    /// 直接结束守卫和它创建的全部进程。只使用本次创建的组号，不读 PID 文件，也不搜索进程名。
    pub fn kill(&mut self) {
        // 守卫回收之前，它的进程号不会被复用。
        if self.guard.id().is_some() {
            let _ = self.guard.start_kill();
            let _ = kill_process_group(self.group, Signal::KILL);
        }
    }

    /// 守卫没有回报就消失时，由本进程回收它那一组，返回系统是否已经确认整组消失。
    async fn reclaim(&mut self) -> bool {
        self.kill();
        let _ = self.guard.wait().await;
        vanished(|| kill_process_group(self.group, Signal::KILL)).await
    }
}

/// 等到整个进程组消失。信号已送达不等于监听已释放，要等系统确认才能交付停止结果或启动下一代。
///
/// 除了 `ESRCH`，任何结果都表示组内还有进程。组内只有刚创建或尚待回收的进程时，macOS 返回 `EPERM` 且
/// 不送达信号，所以每次都重新发送，而不是只查询。
async fn vanished(mut kill: impl FnMut() -> rustix::io::Result<()>) -> bool {
    let gone = async {
        while kill() != Err(Errno::SRCH) {
            sleep(RECLAIM_POLL).await;
        }
    };
    within(RECLAIM_LIMIT, gone).await.is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognizes_only_released_versions_of_cloudflared() {
        for output in ["cloudflared version 2026.12.2 (built 2026-12-01-1200 UTC)\n", "cloudflared version 2026.1.0"] {
            assert!(is_version(output), "{output}");
        }
        for output in [
            "",
            "v26.15.1",
            "cloudflared version DEV (built unknown)",
            "cloudflared version 26.12.2",
            "cloudflared version 2026.12",
            "cloudflared version 2026.12.2beta",
            " cloudflared version 2026.12.2",
        ] {
            assert!(!is_version(output), "{output}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_group_counts_as_gone_only_when_the_system_says_so() {
        // 前两次信号没有送达，第三次送达后仍要等到整组消失。
        let mut answers = vec![Err(Errno::SRCH), Ok(()), Err(Errno::PERM), Err(Errno::PERM)];
        assert!(vanished(|| answers.pop().unwrap()).await);
        assert!(answers.is_empty());
        assert!(!vanished(|| Err(Errno::PERM)).await);
        assert!(!vanished(|| Ok(())).await);
    }
}
