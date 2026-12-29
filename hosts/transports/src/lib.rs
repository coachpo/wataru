//! 内置 UU 与 cloudflared 组件的监管和线路状态。
//!
//! 每个组件都是独立进程。线路池负责启动、共享、退避和停止，并给出可拨号的本地端点；组件退出只影响它自己的
//! 线路，不影响本地入口和其他线路。一次连接失败是否由外层造成也在这里判断，只有这里知道连接实际经过的
//! 组件处于什么状态。出口一侧的 Cloudflare 连接器也由线路池监管，它没有可拨号的端点。

pub mod cloudflare;
mod line;
mod pool;
pub mod uu;

pub use line::{Carrier, Components, Line, Location};
pub use pool::{Occupied, Pool};

use rustix::process::{Pid, Signal, kill_process};
use serde_json::{Map, Value};
use std::{
    ffi::OsString,
    io,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio::process::Child;
use wataru_base::{
    clock::{Tick, Timer},
    fault::errno_name,
    log::log,
};

/// 要求组件退出后到强制结束的时间。UU 组件最多用 4 秒结束会话，守卫在 2 秒后强制结束 cloudflared，
/// 只有组件或守卫自己卡住时才会等满。
const SHUTDOWN: Duration = Duration::from_millis(4_500);

/// 事件、检查进度等跨进程报告。只读写自己认识的字段，其余原样保留。
pub type Report = Map<String, Value>;

/// 以哪个可执行文件的哪个角色启动守卫，见 [`cloudflare::guard()`]。产品中是自身的守卫角色，测试可以替换。
#[derive(Clone, Debug)]
pub struct Program {
    pub path: PathBuf,
    /// 排在守卫自己的参数之前。
    pub args: Vec<OsString>,
}

/// 组件进程交出的一次变化。
enum Event {
    /// UU 组件的新状态。
    State(Arc<uu::State>),
    /// cloudflared 的本地端点已经确认。
    Port(u16),
    /// cloudflared 输出的固定分类。
    Code(String),
    /// 连接器已读取令牌，开始连接 Cloudflare。
    Running,
    /// 连接器是否至少有一条到 Cloudflare 的连接。
    Edge(bool),
    /// 进程监管已结束，此前的变化都已交出。不能确认整组已回收时返回不可重启的错误。
    Exited(Exit),
}

struct Exit {
    /// 只有登录成功时没有。
    code: Option<String>,
    /// 不再自动重启：配置无效，或者不能确认旧进程已经回收。
    fatal: bool,
}

impl Exit {
    fn new(code: impl Into<String>) -> Self {
        Self { code: Some(code.into()), fatal: false }
    }

    fn fatal(code: impl Into<String>) -> Self {
        Self { code: Some(code.into()), fatal: true }
    }
}

/// 报告中的文本字段，缺失时为空串。
fn text<'a>(report: &'a Report, key: &str) -> &'a str {
    report.get(key).and_then(Value::as_str).unwrap_or_default()
}

/// 没有定时器时一直等待。
async fn expired(timer: &mut Option<Timer>) {
    match timer {
        Some(timer) => timer.expired().await,
        None => std::future::pending().await,
    }
}

/// 终态优先于期限，但持续到达的非终态事件不能推迟启动、命令或强制结束的期限。
fn due(timer: &Option<Timer>) -> bool {
    timer.as_ref().is_some_and(|timer| timer.deadline() <= Tick::now())
}

/// 组件从启动或登录到停止：开始时等待结果，要求停止后只等退出。
struct Watch {
    deadline: Option<Timer>,
    stopping: bool,
}

enum Step {
    Progress,
    Stop { timed_out: bool },
    Kill,
    Exited(Exit),
}

impl Watch {
    fn new(limit: Duration) -> Self {
        Self { deadline: Some(Timer::after(limit)), stopping: false }
    }

    /// 停止请求优先，其次是退出和启动成功。只有拿到可用端点时 adopt 才返回 true。
    async fn step(
        &mut self,
        stop: impl Future,
        next: impl Future<Output = Event>,
        adopt: impl FnOnce(Event) -> bool,
    ) -> Step {
        let timed_out = tokio::select! {
            biased;
            _ = stop, if !self.stopping => false,
            event = next => {
                if let Event::Exited(exit) = event {
                    return Step::Exited(exit);
                }
                if !self.stopping && adopt(event) {
                    self.deadline = None;
                }
                if !due(&self.deadline) {
                    return Step::Progress;
                }
                true
            }
            () = expired(&mut self.deadline) => true,
        };
        if self.stopping {
            self.deadline = None;
            Step::Kill
        } else {
            self.stopping = true;
            self.deadline = Some(Timer::after(SHUTDOWN));
            Step::Stop { timed_out }
        }
    }
}

/// 系统拒绝启动组件。对外只有笼统的错误码，原因只能在日志里看到。
fn log_refusal(name: &str, program: &Path, error: &io::Error) {
    let reason = error.raw_os_error().and_then(errno_name).unwrap_or("EIO");
    log(format_args!("{name} 传输退出（spawn {} {reason}）", program.display()));
}

/// 发送 SIGTERM。已经回收的进程没有进程号，不会误发给复用它的进程。
fn terminate(child: &Child) {
    if let Some(pid) = child.id().and_then(|id| Pid::from_raw(id as i32)) {
        let _ = kill_process(pid, Signal::TERM);
    }
}
