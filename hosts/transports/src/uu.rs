//! 内置 UU 组件 `uu-client` 的机器接口。
//!
//! 标准输出每行一个 JSON 事件。向标准输入写一行即索取当前状态，关闭标准输入即要求退出；监管者被强制
//! 结束时管道随之关闭，组件同样会退出。会话断开由组件自行恢复，这里不另建重连循环。

use crate::{Event, Exit, Report, due, expired, log_refusal, terminate, text};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    env, io,
    net::SocketAddr,
    process::Stdio,
    sync::{Arc, Mutex, MutexGuard},
    time::{Duration, SystemTime},
};
use tokio::{
    io::{AsyncBufReadExt, BufReader, Split},
    process::{Child, ChildStdin, ChildStdout},
    sync::watch,
};
use wataru_base::{
    Abort, Fault, Result,
    clock::{Timer, iso, within},
};
use wataru_config::UuStatus;

/// 机器接口的版本。参数、事件或字段不兼容时双方都会改变它。
const CONTROL: u64 = 1;
pub(crate) const HELPER: &str = "ERR_UU_HELPER";
/// 取消后留给组件收尾和释放登录锁的时间。
const CANCEL_GRACE: Duration = Duration::from_secs(2);
const REFRESH_LIMIT: Duration = Duration::from_secs(1);
/// 连接层失败可能由外层会话造成；证书、认证和目标返回的错误与它无关。读响应正文时的中断只以
/// `ERR_INCOMPLETE_RESPONSE` 上报。
const CONNECTION_CODES: [&str; 6] =
    ["ECONNRESET", "ECONNREFUSED", "EPIPE", "ETIMEDOUT", "ERR_TUNNEL_CLOSED", "ERR_INCOMPLETE_RESPONSE"];
/// 不需要用户处理、稍后可能自行恢复的原因。
const TEMPORARY: [&str; 11] = [
    "ERR_UU_CONNECTING",
    "ERR_UU_SERVICE_UNREACHABLE",
    "ERR_UU_SERVICE_REJECTED",
    "ERR_UU_DEVICE_OFFLINE",
    "ERR_UU_DEVICE_UNAVAILABLE",
    "ERR_UU_NEGOTIATION_FAILED",
    "ERR_UU_SESSION_LOST",
    "ERR_UU_TARGET_REFUSED",
    "ERR_UU_TARGET_TIMEOUT",
    "ERR_UU_TARGET_BUSY",
    "ERR_UU_TARGET_FAILED",
];
/// 设备对最近一次映射请求的答复。
const TARGET_STATES: [&str; 6] = ["unknown", "accepted", "refused", "timeout", "busy", "failed"];
/// 建立数据会话的各个步骤。
const CHANNEL_STAGES: [&str; 10] =
    ["joining", "room", "tool_granted", "offer", "answer", "ice", "dtls", "sctp", "opening_channels", "ready"];
/// 映射没有开通的原因。
const MAPPING_FAILURES: [&str; 9] = [
    "waiting_timeout",
    "ack_timeout",
    "remote_timeout",
    "remote_rejected",
    "malformed",
    "unexpected_reply",
    "cancelled",
    "local_busy",
    "stream_failure",
];
/// 再大的整数经过双精度数字就不准确了。
const MAX_COUNT: f64 = ((1_u64 << 53) - 1) as f64;

/// 组件给出的蛇形名称对应的错误码。
fn code(name: &str) -> String {
    format!("ERR_UU_{}", name.to_ascii_uppercase())
}

/// 只认已知的名称。
fn known(name: Option<&str>, names: &[&'static str]) -> Option<&'static str> {
    names.iter().copied().find(|known| name == Some(*known))
}

/// 只认非负整数。数字不一定写成整数的形式。
fn count(value: &Value) -> Option<u64> {
    let count = value.as_f64()?;
    (count.fract() == 0.0 && (0.0..=MAX_COUNT).contains(&count)).then_some(count as u64)
}

/// 用对象字面量构造一组状态，值为 `null` 的字段视为没有。
fn present(value: Value) -> Report {
    let Value::Object(mut fields) = value else { unreachable!("状态是对象") };
    fields.retain(|_, value| !value.is_null());
    fields
}

/// 经 UU 到达出口的一条线路。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Config {
    pub helper: String,
    /// 登录状态所在的目录，同时只能由一个常驻组件使用。
    pub state_dir: String,
    pub device_id: String,
    /// 从那台设备访问出口的端点。
    pub target: String,
    /// 本地入口的端口，组件分配自己的端口时要避开它。
    pub listen_port: u16,
}

/// 一次性命令。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Command {
    Login,
    Devices,
    Logout,
    Status,
}

struct Terms {
    name: &'static str,
    /// 比组件自己的期限长。Mac 睡眠的时间只计入这里，因此仍可能先到。
    limit: Duration,
    /// 到期时的错误码。联网的命令到期说明服务没有答复，不当作组件损坏。
    overdue: Option<&'static str>,
}

impl Command {
    fn terms(self) -> Terms {
        let (name, seconds, overdue) = match self {
            Self::Login => ("login", 305, Some("ERR_UU_LOGIN_TIMEOUT")),
            Self::Devices => ("devices", 18, Some("ERR_UU_SERVICE_UNREACHABLE")),
            Self::Logout => ("logout", 5, None),
            Self::Status => ("status", 5, None),
        };
        Terms { name, limit: Duration::from_secs(seconds), overdue }
    }
}

/// 组件能否在本机运行，并使用双方约定的接口。
pub async fn check(helper: &str, state_dir: &str) -> Result<()> {
    let terms = Terms { name: "version", limit: Duration::from_secs(5), overdue: None };
    let version = execute(helper, state_dir, terms, &Abort::new(), |_| {})
        .await
        .map_err(|_| Fault::new(HELPER, "内置 UU 组件无法运行，请重新安装应用。"))?;
    if version["name"] != "uu-client" || version["control"] != CONTROL {
        return Err(Fault::new("ERR_PROJECT", "内置 UU 组件与 Wataru 不配套，请重新安装应用。")
            .with_field("corePath")
            .with_capability("uu"));
    }
    Ok(())
}

/// 执行一次命令并返回它的结果，途中的事件立即交给 `on_event`。
///
/// 组件退出后才返回，取消也不例外：否则紧接着的下一次登录会遇到仍被占用的登录锁。登录事件里的二维码
/// 等同于凭据，调用方不得写入日志或文件。
pub async fn run(
    helper: &str,
    state_dir: &str,
    command: Command,
    signal: &Abort,
    on_event: impl FnMut(Value),
) -> Result<Value> {
    execute(helper, state_dir, command.terms(), signal, on_event).await
}

async fn execute(
    helper: &str,
    state_dir: &str,
    terms: Terms,
    signal: &Abort,
    mut on_event: impl FnMut(Value),
) -> Result<Value> {
    let cancelled = || Fault::aborted("操作已取消");
    if signal.is_aborted() {
        return Err(cancelled());
    }
    let mut component = Component::start(helper, state_dir, &[terms.name], Stdio::null())
        .map_err(|_| Fault::new(HELPER, "无法启动内置 UU 组件"))?;
    let mut deadline = Some(Timer::after(terms.limit));
    let mut last = None;
    let (mut cancelling, mut overdue) = (false, false);
    loop {
        tokio::select! {
            biased;
            _ = signal.aborted(), if !cancelling => {
                cancelling = true;
                component.stdin = None;
                deadline = Some(Timer::after(CANCEL_GRACE));
            }
            event = component.next() => match event {
                Some(event) if matches!(event["event"].as_str(), Some("result" | "error")) => last = Some(event),
                Some(event) => on_event(event),
                None => break,
            },
            () = expired(&mut deadline) => {}
        }
        if due(&deadline) {
            deadline = None;
            overdue = true;
            component.kill();
        }
    }
    if signal.is_aborted() {
        return Err(cancelled());
    }
    match last {
        Some(mut event) if event["event"] == "result" => Ok(event["data"].take()),
        Some(event) => {
            let message = event["message"].as_str().unwrap_or_default().to_owned();
            Err(Fault::new(code(event["code"].as_str().unwrap_or_default()), message))
        }
        None => Err(match terms.overdue.filter(|_| overdue) {
            Some(code) => Fault::new(code, "内置 UU 组件没有按时应答"),
            None => Fault::new(HELPER, "内置 UU 组件没有应答"),
        }),
    }
}

/// 一个组件进程。
struct Component {
    child: Child,
    /// 关闭它就是要求组件退出。必须单独持有：`Child::wait` 会先关闭留在 `Child` 里的标准输入。
    stdin: Option<ChildStdin>,
    /// 读完后为 `None`。
    output: Option<Split<BufReader<ChildStdout>>>,
}

impl Component {
    fn start(helper: &str, state_dir: &str, args: &[&str], stderr: Stdio) -> io::Result<Self> {
        let mut command = tokio::process::Command::new(helper);
        command.args(["--json", "--state-dir", state_dir]).args(args);
        // 预检取消时会直接丢弃整个 future，不能只靠组件读到标准输入关闭后自行退出。
        command.kill_on_drop(true);
        // 只保留查找程序和字符集所需的变量，组件得不到隧道凭据。
        command.env_clear();
        for name in ["PATH", "LANG"] {
            if let Some(value) = env::var_os(name) {
                command.env(name, value);
            }
        }
        let mut child = command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(stderr).spawn()?;
        let output = child.stdout.take().expect("已接管标准输出");
        Ok(Self { stdin: child.stdin.take(), output: Some(BufReader::new(output).split(b'\n')), child })
    }

    /// 下一个事件。`None` 表示进程已经回收，此前的事件都已交出。取消安全。
    async fn next(&mut self) -> Option<Value> {
        while let Some(output) = &mut self.output {
            match output.next_segment().await {
                // 进程被强制结束时，最后一行可能不完整。
                Ok(Some(line)) => {
                    if let Ok(event) = serde_json::from_slice(&line) {
                        return Some(event);
                    }
                }
                _ => self.output = None,
            }
        }
        let _ = self.child.wait().await;
        None
    }

    fn kill(&mut self) {
        let _ = self.child.start_kill();
    }
}

/// `run` 所报告状态中用到的部分。
#[derive(Deserialize)]
pub(crate) struct State {
    /// 本地端点。端口由系统在启动时分配，进程存活期间不变。
    pub listen: SocketAddr,
    session: String,
    identity: String,
    generation: u64,
    route: String,
    target_state: String,
    device_online: Option<bool>,
    error: Option<Cause>,
    /// Unix 毫秒。
    retry_at: Option<u64>,
    streams: Streams,
    /// 本次协商的通道统计，可以没有。
    #[serde(default)]
    channels: Value,
    version: Option<String>,
    /// 组件此刻使用的外层地址，只在管道上输出。
    outside: Option<Vec<String>>,
}

#[derive(Deserialize)]
struct Cause {
    code: String,
}

/// 只用于展示的计数。JSON 数字不一定写成整数。
#[derive(Deserialize)]
struct Streams {
    active: f64,
    connecting: f64,
    draining: f64,
    /// 建流结果和流量。发出过映射请求之后还有 `mapping`。
    #[serde(flatten)]
    totals: Value,
}

impl State {
    /// 会话或目标不可用时的错误码，外层正常时为 `None`。
    fn problem(&self) -> Option<String> {
        if self.session != "connected" {
            let cause = self.error.as_ref().map_or("connecting", |cause| &cause.code);
            return Some(code(if self.identity == "expired" { "login_expired" } else { cause }));
        }
        match self.target_state.as_str() {
            "unknown" | "accepted" => None,
            state if TARGET_STATES.contains(&state) => Some(code(&format!("target_{state}"))),
            _ => Some("ERR_UU_TARGET_FAILED".to_owned()),
        }
    }

    pub fn status(&self) -> UuStatus {
        let Streams { active, connecting, draining, .. } = &self.streams;
        UuStatus {
            session: self.session.clone(),
            identity: self.identity.clone(),
            generation: self.generation,
            route: self.route.clone(),
            device_online: self.device_online,
            problem: self.problem(),
            connections: (active + connecting + draining) as u64,
            version: self.version.clone(),
        }
    }

    /// 映射停在哪一步，供控制台诊断。
    ///
    /// 控制快照也是诊断报告的来源，只转交分类、标志和计数，不转交组件的原始消息、流标识和错误文本。组件没有报告
    /// 或无法识别的一律省略：没有证据不等于零。
    pub fn diagnostics(&self) -> Report {
        let (Streams { active, totals, .. }, channels) = (&self.streams, &self.channels);
        let mapping = &totals["mapping"];
        let failure = |name: &str| known(mapping[name].as_str(), &MAPPING_FAILURES);
        let target = known(Some(&self.target_state), &TARGET_STATES).filter(|_| self.session == "connected");
        // 会话中断或新的请求已经成功时，累计的最近一次失败解释不了当前会话。
        let refused = target.filter(|target| !matches!(*target, "unknown" | "accepted"));
        present(json!({
            "targetState": target,
            "targetFailure": refused.and_then(|_| failure("last_target_failure")),
            "channels": channels.is_object().then(|| present(json!({
                "stage": known(channels["stage"].as_str(), &CHANNEL_STAGES),
                "controlAck": channels["control_ack"].as_bool(), "fileAck": channels["file_ack"].as_bool(),
                "controlReceived": channels["control_received"].as_bool(),
                "toolStatus": channels["tool_status"].as_bool(),
                "synWritten": count(&channels["syn_written"]), "ackReceived": count(&channels["ack_received"]),
                "ignored": count(&channels["ignored"]), "invalid": count(&channels["invalid"]),
            }))),
            "mapping": mapping.is_object().then(|| present(json!({
                "synQueued": count(&mapping["syn_queued"]), "ackMatched": count(&mapping["ack_matched"]),
                "ackRejected": count(&mapping["ack_rejected"]), "remoteTimeouts": count(&mapping["remote_timeouts"]),
                "ackUnmatched": count(&mapping["ack_unmatched"]), "malformed": count(&mapping["malformed"]),
                "waitingTimeouts": count(&mapping["waiting_timeouts"]),
                "ackTimeouts": count(&mapping["ack_timeouts"]), "cancelled": count(&mapping["cancelled"]),
                "firstFailure": failure("first_failure"), "lastFailure": failure("last_failure"),
                "active": count(&json!(active)), "opened": count(&totals["opened"]),
                "failed": count(&totals["failed"]), "bytesSent": count(&totals["bytes_sent"]),
                "bytesReceived": count(&totals["bytes_received"]),
            }))),
        }))
    }

    /// 组件下一次重试的时间。
    pub fn retry_at(&self) -> Option<String> {
        self.retry_at.map(|ms| iso(SystemTime::UNIX_EPOCH + Duration::from_millis(ms)))
    }

    /// 已建立的会话所走的路径，未知时为 `None`。
    pub fn path(&self) -> Option<String> {
        (self.session == "connected" && self.route != "unknown").then(|| self.route.clone())
    }
}

/// 一个常驻组件的共享句柄。组件换代后旧句柄仍指向原来的进程，迟到的查询不会落到新组件上。
pub(crate) struct Link {
    inner: Mutex<Inner>,
    /// 组件已经应答到第几次索取，退出后为最大值。
    answered: watch::Sender<u64>,
}

struct Inner {
    stdin: Option<ChildStdin>,
    /// 已发出的索取次数。
    asked: u64,
    /// 本代组件最近一次采集外层地址所需的最小应答序号，超时后仍有效。
    outside_since: u64,
    /// 达到门槛但尚未交给线路池的最新地址，空集也要交付。
    outside: Option<Vec<String>>,
    /// 最近一份状态，组件退出后清空。
    state: Option<Arc<State>>,
}

impl Inner {
    /// 管道是非阻塞的。只有写入的行才计数，序号因此不会错位。
    fn ask(&mut self) -> Option<u64> {
        rustix::io::write(self.stdin.as_ref()?, b"\n").ok()?;
        self.asked += 1;
        Some(self.asked)
    }
}

impl Link {
    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().expect("UU 组件状态锁")
    }

    /// 会话、目标或组件本身不可用时的错误码。
    pub fn problem(&self) -> Option<String> {
        self.lock().state.as_ref().map_or(Some(HELPER.to_owned()), |state| state.problem())
    }

    pub fn take_outside(&self) -> Option<Vec<String>> {
        self.lock().outside.take()
    }

    /// 开始新一轮地址采集。即使写入失败，旧轮次已缓存或迟到的状态也不能替代新地址。
    pub fn ask_outside(&self) -> Option<u64> {
        let mut inner = self.lock();
        inner.outside = None;
        inner.outside_since = inner.asked + 1;
        inner.ask()
    }

    /// 等待索取的状态，到期或组件退出也会返回。
    pub async fn wait_for(&self, number: u64) {
        let mut answered = self.answered.subscribe();
        let answer = async { answered.wait_for(|count| *count >= number).await.is_ok() };
        within(REFRESH_LIMIT, answer).await;
    }

    /// 把由外层造成的连接失败归到 UU 阶段。其余报告原样返回，包括还没有拨向组件的本机接入阶段。
    pub async fn explain(&self, mut report: Report) -> Report {
        let connecting = text(&report, "stage") == "TCP/TLS";
        if text(&report, "code").is_empty() && text(&report, "outcome").is_empty() {
            // 会话建立之前，这一步仍在等待 UU，不能显示为正在连接出口。
            if connecting && self.problem().is_some() {
                report.insert("stage".into(), "UU".into());
            }
            return report;
        }
        if text(&report, "stage") == "LOCAL" || !CONNECTION_CODES.contains(&text(&report, "code")) {
            return report;
        }
        if self.problem().is_none() {
            // 组件复位连接时已经更新了状态，但那一行可能还在管道里。归因不改变地址采集的门槛。
            let request = self.lock().ask();
            if let Some(number) = request {
                self.wait_for(number).await;
            }
        }
        let Some(code) = self.problem() else { return report };
        // 目标状态只能解释尚未建立的内层连接。
        if code.starts_with("ERR_UU_TARGET_") && !connecting {
            return report;
        }
        if report.contains_key("retryable") {
            report.insert("retryable".into(), TEMPORARY.contains(&code.as_str()).into());
        }
        report.insert("stage".into(), "UU".into());
        report.insert("code".into(), code.into());
        report
    }
}

/// 一次常驻的传输，拥有组件进程。
pub(crate) struct Transport {
    component: Component,
    link: Arc<Link>,
    /// 最近交出的状态应答到第几次索取。
    answered: u64,
    /// 组件退出前说明的原因。
    fault: Option<String>,
}

impl Transport {
    pub fn start(config: &Config) -> Result<Self, Exit> {
        let port = config.listen_port.to_string();
        let args = ["run", "--device", &config.device_id, "--target", &config.target, "--avoid-port", &port];
        let started = Component::start(&config.helper, &config.state_dir, &args, Stdio::inherit());
        let mut component = started.map_err(|error| {
            log_refusal("UU", config.helper.as_ref(), &error);
            Exit::new(HELPER)
        })?;
        let inner = Inner { stdin: component.stdin.take(), asked: 0, outside_since: 0, outside: None, state: None };
        let link = Arc::new(Link { inner: Mutex::new(inner), answered: watch::Sender::new(0) });
        Ok(Self { component, link, answered: 0, fault: None })
    }

    pub fn link(&self) -> Arc<Link> {
        self.link.clone()
    }

    /// 下一份状态，或者进程已经退出。取消安全。
    pub async fn next(&mut self) -> Event {
        // 调用方已经采纳上一份状态，此时才放行等它的索取。
        self.link.answered.send_replace(self.answered);
        while let Some(mut event) = self.component.next().await {
            match event["event"].as_str() {
                Some("error") => self.fault = event["code"].as_str().map(code),
                Some("state") => {
                    if let Ok(mut state) = State::deserialize(event["state"].take()) {
                        self.answered = event["asked"].as_u64().unwrap_or_default();
                        let mut inner = self.link.lock();
                        if let Some(outside) = state.outside.take()
                            && self.answered >= inner.outside_since
                        {
                            inner.outside = Some(outside);
                        }
                        let state = Arc::new(state);
                        inner.state = Some(state.clone());
                        return Event::State(state);
                    }
                }
                _ => {}
            }
        }
        {
            let mut inner = self.link.lock();
            (inner.stdin, inner.state, inner.outside) = (None, None, None);
        }
        self.answered = u64::MAX;
        self.link.answered.send_replace(self.answered);
        Event::Exited(Exit::new(self.fault.take().unwrap_or_else(|| HELPER.to_owned())))
    }

    /// 要求组件结束会话并退出。
    pub fn stop(&self) {
        self.link.lock().stdin = None;
        terminate(&self.component.child);
    }

    pub fn kill(&mut self) {
        self.component.kill();
    }
}
