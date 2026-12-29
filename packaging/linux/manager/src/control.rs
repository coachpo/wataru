//! 与监管者通信：提交操作，或在后台创建监管者。

use crate::{
    MANAGER,
    command::spawn_failed,
    package::{Environment, Package, Role},
    service::Component,
    settings::Settings,
    supervisor::{Report, serve},
};
use rustix::process::{Pid, Signal, kill_process, setsid};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{io, path::Path, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::UnixStream,
    process::Command,
};
use wataru_base::{Fault, Result, clock::within};
use wataru_process::{
    files::{create_dir, open_log},
    instance::{connect, is_absent, read_pid},
    ipc,
};

/// 等待监管者应答的空闲期限，长于停止或启动一个组件所需的时间。
const ANSWER_LIMIT: Duration = Duration::from_secs(35);
/// 等待后台监管者完成初次启动的期限。
const STARTUP_LIMIT: Duration = Duration::from_secs(30);
/// 比组件的停止宽限期长，给监管者留出撤下实例的时间。
const WITHDRAW_LIMIT: Duration = Duration::from_secs(10);
const REAP_LIMIT: Duration = Duration::from_secs(2);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    Status,
    Stop,
    Start,
    Restart,
}

impl Action {
    fn name(self) -> &'static str {
        match self {
            Self::Status => "status",
            Self::Stop => "stop",
            Self::Start => "start",
            Self::Restart => "restart",
        }
    }

    pub fn parse(name: &str) -> Option<Self> {
        [Self::Status, Self::Stop, Self::Start, Self::Restart].into_iter().find(|action| action.name() == name)
    }
}

/// 控制请求，以关闭写方向结束。
///
/// 三个路径共同标识一个实例，监管者逐字核对，避免操作到另一安装目录或另一份配置的实例。这个格式与
/// 旧版本相同，双方因此能明确拒绝对方，而不会误判为没有运行。
#[derive(Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Request {
    root: String,
    config_file: String,
    pid_file: String,
    action: String,
    /// 省略时为全部组件。
    #[serde(skip_serializing_if = "Option::is_none", deserialize_with = "requested_role")]
    role: Option<String>,
}

// 缺省值由 Request 的 default 提供。显式 null 不能把单组件操作变成全部组件操作。
fn requested_role<'de, D: serde::Deserializer<'de>>(input: D) -> std::result::Result<Option<String>, D::Error> {
    String::deserialize(input).map(Some)
}

impl Request {
    fn new(package: &Package, action: Action, role: Option<Role>) -> Self {
        let text = |path: &Path| path.to_string_lossy().into_owned();
        Self {
            root: text(&package.root),
            config_file: text(&package.config_file()),
            pid_file: text(&package.pid_file()),
            action: action.name().to_owned(),
            role: role.map(|role| role.name().to_owned()),
        }
    }

    /// 监管者核对收到的请求。
    pub fn accept(package: &Package, text: &[u8]) -> Result<(Action, Option<Role>)> {
        let unknown = || Fault::plain("未知监管请求");
        let request: Self = serde_json::from_slice(text).map_err(|_| unknown())?;
        let own = Self::new(package, Action::Status, None);
        if (request.root, request.config_file, request.pid_file) != (own.root, own.config_file, own.pid_file) {
            return Err(Fault::plain("监管实例归属不符，请使用原程序和原状态目录停止服务"));
        }
        let action = Action::parse(&request.action).ok_or_else(unknown)?;
        let role = request.role.map(|name| Role::parse(&name).ok_or_else(unknown)).transpose()?;
        Ok((action, role))
    }
}

/// 请求正在运行的监管者执行操作。没有监管者时返回 `None`。
///
/// 只有确定没有监听者才算没有运行；超时、权限错误和归属不符都是错误。
pub async fn request(package: &Package, action: Action, role: Option<Role>) -> Result<Option<Value>> {
    let pid_file = package.pid_file();
    let Some(pid) = read_pid(&pid_file)? else { return Ok(None) };
    let stream = match connect(&pid_file, pid) {
        Ok(stream) => stream,
        Err(error) if is_absent(&error) => return Ok(None),
        Err(error) => return Err(Fault::syscall("connect", &error, pid_file.display())),
    };
    let text = json!(Request::new(package, action, role)).to_string();
    let answer = exchange(stream, &text).await?;
    let answer = serde_json::from_slice(&answer).map_err(|_| Fault::plain("监管应答不完整，请查询状态"))?;
    checked(answer).map(Some)
}

/// 操作没有执行时只有 `error` 一项。
fn checked(answer: Value) -> Result<Value> {
    match answer.get("error").and_then(Value::as_str) {
        Some(error) => Err(Fault::plain(error.to_owned())),
        None => Ok(answer),
    }
}

async fn exchange(mut stream: UnixStream, text: &str) -> Result<Vec<u8>> {
    let failed = |call: &'static str| move |error: io::Error| Fault::syscall(call, &error, "");
    stream.write_all(text.as_bytes()).await.map_err(failed("write"))?;
    stream.shutdown().await.map_err(failed("write"))?;
    let mut answer = Vec::new();
    loop {
        match within(ANSWER_LIMIT, stream.read_buf(&mut answer)).await {
            Some(Ok(0)) => return Ok(answer),
            Some(Ok(_)) => {}
            Some(Err(error)) => return Err(failed("read")(error)),
            None => return Err(Fault::plain("监管请求超时，请查询状态")),
        }
    }
}

/// 执行操作。没有监管者时，启动类操作在后台创建一个，其余操作按配置给出静止状态。
pub async fn manage(package: &Package, action: Action, role: Option<Role>) -> Result<Value> {
    if let Some(report) = request(package, action, role).await? {
        return Ok(report);
    }
    if matches!(action, Action::Start | Action::Restart) {
        create_dir(&package.state)?;
        return detach(package, role).await;
    }
    let idle =
        |settings: Settings| Role::selected(role).map(|role| (role, Component::idle(settings.enabled(role)))).collect();
    let components = Settings::read(package)?.map(idle).unwrap_or_default();
    Ok(json!(Report { manager: None, components, errors: Vec::new() }))
}

/// 派生后台监管者，等它报告初次启动的结果。之后它独立运行。
async fn detach(package: &Package, role: Option<Role>) -> Result<Value> {
    let log_file = package.state.join("manager.log");
    let log = open_log(&log_file)?;
    // 发送端要一直持有：它一关闭，监管者就会认为启动命令已经离开。
    let ((_sender, mut receiver), channel) = ipc::pair()?;
    let mut command = Command::new(package.bin("wataru"));
    command.arg(MANAGER).args(role.map(Role::name)).env(ipc::ENV, "stdin");
    let mut child =
        command.stdin(channel).stdout(log.try_clone()?).stderr(log).spawn().map_err(spawn_failed(&command))?;
    // 只留下子进程那一份描述符，它退出时这里才能读到结束。
    drop(command);
    let fault = match within(STARTUP_LIMIT, receiver.recv()).await {
        Some(Some(answer)) => return checked(answer),
        Some(None) => Fault::plain(format!("监管启动失败，详见 {}", log_file.display())),
        None => Fault::plain("监管启动超时"),
    };
    // 只撤回本次派生且尚未回收的子进程。监管者将 SIGTERM 排在启动之后，启动卡住时也必须能收尾。
    if let Some(pid) = child.id().and_then(|pid| Pid::from_raw(pid.cast_signed())) {
        let _ = kill_process(pid, Signal::TERM);
    }
    if within(WITHDRAW_LIMIT, child.wait()).await.is_none() {
        within(REAP_LIMIT, child.kill()).await.ok_or_else(|| Fault::timed_out("无法确认监管者退出，请查询状态"))??;
    }
    Err(fault)
}

/// 后台监管进程的主体，经父子通道向启动命令报告一次结果。
pub async fn hosted(args: Vec<String>) -> Result<i32> {
    let (starter, _receiver) =
        ipc::inherited().transpose()?.ok_or_else(|| Fault::plain("后台监管者只能由 wataru start 启动"))?;
    // 脱离启动命令的会话，终端关闭后继续运行。
    setsid().map_err(io::Error::from)?;
    let role = args.first().and_then(|name| Role::parse(name));
    let package = Package::current(Environment::inherited()?)?;
    let report = async |report: Report| {
        starter.send(&report);
        starter.flushed().await;
        // 启动命令已经离开，没有人得到结果。
        starter.is_open()
    };
    if let Err(fault) = serve(package, role, report).await {
        starter.send(&json!({ "error": fault.message }));
        starter.flushed().await;
        return Ok(1);
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::Sandbox;
    use std::{fs, future::pending};
    use tokio::select;
    use wataru_process::instance::Channel;

    /// 由用例扮演监管者。没有应答时一直保持连接。
    async fn answered(sandbox: &Sandbox, answer: Option<&str>) -> Result<Option<Value>> {
        let package = &sandbox.package;
        let channel = Channel::open(&package.pid_file()).unwrap();
        let manager = async {
            let mut stream = channel.accept().await.unwrap();
            let mut text = Vec::new();
            stream.read_to_end(&mut text).await.unwrap();
            assert_eq!(Request::accept(package, &text).unwrap(), (Action::Stop, Some(Role::Uu)));
            if let Some(answer) = answer {
                stream.write_all(answer.as_bytes()).await.unwrap();
                drop(stream);
            }
            pending::<()>().await;
        };
        let result = select! {
            result = request(package, Action::Stop, Some(Role::Uu)) => result,
            () = manager => unreachable!("扮演者一直等待"),
        };
        channel.close().unwrap();
        result
    }

    #[tokio::test]
    async fn only_a_complete_answer_counts() {
        let sandbox = Sandbox::new();
        assert_eq!(request(&sandbox.package, Action::Stop, None).await, Ok(None));
        let report = json!({ "manager": 1, "components": {}, "errors": ["x"] });
        assert_eq!(answered(&sandbox, Some(&report.to_string())).await, Ok(Some(report.clone())));
        for (answer, expected) in [
            ("", "监管应答不完整，请查询状态"),
            (&report.to_string()[..20], "监管应答不完整，请查询状态"),
            ("{\"error\":\"服务正在停止\"}", "服务正在停止"),
        ] {
            assert_eq!(answered(&sandbox, Some(answer)).await.unwrap_err().to_string(), expected);
        }
        // 记录还在而没有监听者，才是没有运行。
        fs::write(sandbox.package.pid_file(), "4000000\n").unwrap();
        assert_eq!(request(&sandbox.package, Action::Stop, None).await, Ok(None));
    }

    #[tokio::test(start_paused = true)]
    async fn silence_is_not_mistaken_for_absence() {
        let began = tokio::time::Instant::now();
        let fault = answered(&Sandbox::new(), None).await.unwrap_err();
        assert_eq!(fault.to_string(), "监管请求超时，请查询状态");
        assert_eq!(began.elapsed(), ANSWER_LIMIT);
    }

    #[tokio::test]
    async fn the_first_message_decides_a_background_start() {
        let sandbox = Sandbox::new();
        let start = async |script: &str| {
            sandbox.component("wataru", script);
            detach(&sandbox.package, Some(Role::Uu)).await
        };
        let script = "[ \"$*\" = 'manager uu' ] && echo '{\"manager\":7,\"errors\":[]}' >&0";
        assert_eq!(start(script).await, Ok(json!({ "manager": 7, "errors": [] })));
        assert_eq!(start("echo '{\"error\":\"原因\"}' >&0").await.unwrap_err().to_string(), "原因");
        let log = sandbox.package.state.join("manager.log");
        let fault = start("echo 说明 >&2; exit 3").await.unwrap_err();
        assert_eq!(fault.to_string(), format!("监管启动失败，详见 {}", log.display()));
        assert_eq!(fs::read_to_string(log).unwrap(), "说明\n");
    }

    /// 只快进正在测试的期限，给真正的子进程留出处理信号的时间。
    async fn expire_after(mark: &Path, delay: Duration) {
        let marked = async {
            while !mark.exists() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        within(Duration::from_secs(5), marked).await.expect("未收到监管者的标记");
        tokio::time::pause();
        tokio::time::advance(delay).await;
        tokio::time::resume();
    }

    #[tokio::test]
    async fn a_background_start_that_never_reports_is_withdrawn() {
        let sandbox = Sandbox::new();
        let script =
            "trap 'echo 已退出 > \"$0.mark\"; exit 0' TERM\necho 已启动 > \"$0.mark\"\nwhile :; do sleep 0.02; done";
        sandbox.component("wataru", script);
        let mark = sandbox.package.bin("wataru.mark");
        let began = tokio::time::Instant::now();
        let expire = async {
            expire_after(&mark, STARTUP_LIMIT).await;
            pending::<()>().await;
        };
        let result = select! {
            result = detach(&sandbox.package, None) => result,
            () = expire => unreachable!("之后一直等待"),
        };
        assert_eq!(result.unwrap_err().to_string(), "监管启动超时");
        assert_eq!(began.elapsed().as_secs(), STARTUP_LIMIT.as_secs());
        // 返回时进程已经收尾完毕，不会稍后才出现一个实例。
        assert_eq!(fs::read_to_string(mark).unwrap(), "已退出\n");
    }

    #[tokio::test]
    async fn a_stuck_manager_is_reaped_even_if_it_ignores_termination() {
        for (close, reason) in [("", "监管启动超时"), ("exec 0<&-", "监管启动失败")] {
            let sandbox = Sandbox::new();
            let script = format!(
                r#"
trap 'trap "" TERM; echo $$ > "$0.terminating"; exec sleep 60' TERM
: > "$0.started"
{close}
while :; do sleep 0.02; done"#
            );
            sandbox.component("wataru", &script);
            let terminating = sandbox.package.bin("wataru.terminating");
            let expire = async {
                if close.is_empty() {
                    expire_after(&sandbox.package.bin("wataru.started"), STARTUP_LIMIT).await;
                }
                expire_after(&terminating, WITHDRAW_LIMIT).await;
                tokio::time::sleep(Duration::from_secs(2)).await;
            };
            let fault = select! {
                result = detach(&sandbox.package, None) => result.unwrap_err(),
                () = expire => panic!("监管者收到 SIGTERM 后启动命令仍未返回"),
            };
            assert!(fault.to_string().starts_with(reason), "{fault}");
            let pid = fs::read_to_string(terminating).unwrap();
            assert!(!Path::new("/proc").join(pid.trim()).exists());
        }
    }

    #[test]
    fn requests_name_the_instance_they_are_meant_for() {
        let package = Sandbox::new().package.clone();
        let encode = |request: &Request| json!(request).to_string();
        let request = Request::new(&package, Action::Restart, Some(Role::Uu));
        let expected = json!({
            "root": package.root, "configFile": package.config_file(), "pidFile": package.pid_file(),
            "action": "restart", "role": "uu",
        });
        assert_eq!(encode(&request), expected.to_string());
        let accept = |request: Request| Request::accept(&package, encode(&request).as_bytes());
        assert_eq!(accept(request).unwrap(), (Action::Restart, Some(Role::Uu)));
        let request = Request::new(&package, Action::Status, None);
        assert!(!encode(&request).contains("role"));
        assert_eq!(accept(request).unwrap(), (Action::Status, None));

        let change: [fn(&mut Request); 3] =
            [|request| request.root += "/", |request| request.config_file.clear(), |request| request.pid_file += "x"];
        for change in change {
            let mut request = Request::new(&package, Action::Stop, None);
            change(&mut request);
            assert!(accept(request).unwrap_err().to_string().contains("归属不符"));
        }
        for (action, role) in [("kill", None), ("", None), ("stop", Some("relay"))] {
            let role = role.map(str::to_owned);
            let request = Request { action: action.into(), role, ..Request::new(&package, Action::Stop, None) };
            assert_eq!(accept(request).unwrap_err().to_string(), "未知监管请求");
        }
        assert!(Request::accept(&package, b"{}").unwrap_err().to_string().contains("归属不符"));
        assert_eq!(Request::accept(&package, b"{").unwrap_err().to_string(), "未知监管请求");
    }
}
