//! 每个用例独立的状态目录，以及对被派生进程的观察。

use crate::kernel;
use serde_json::{Value, json};
use std::{
    fs,
    path::{Path, PathBuf},
    process::Stdio,
    sync::Mutex,
    thread,
    time::Duration,
};
use tokio::{process::Command, time::Instant};
use wataru_base::{Abort, Result};
use wataru_config::{Configuration, Plan};
use wataru_process::instance::read_pid;
use wataru_supervisor::{Command as Control, Launch, Role, Setup, Work, command, launch};

/// 等待条件成立，返回它给出的值。
pub async fn eventually<T>(what: &str, mut check: impl AsyncFnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        if let Some(value) = check().await {
            return value;
        }
        assert!(Instant::now() < deadline, "没有等到：{what}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// 进程是否仍在运行。已经结束、只等父进程回收的不算。
pub fn alive(pid: u32) -> bool {
    if let Ok(stat) = fs::read_to_string(format!("/proc/{pid}/stat")) {
        return !matches!(stat.rsplit_once(") ").map(|(_, rest)| &rest[..1]), Some("Z" | "X"));
    }
    cfg!(not(target_os = "linux"))
        && rustix::process::Pid::from_raw(pid as i32).is_some_and(|pid| rustix::process::test_kill_process(pid).is_ok())
}

pub fn kill(pid: u64) {
    let pid = rustix::process::Pid::from_raw(pid as i32).unwrap();
    rustix::process::kill_process(pid, rustix::process::Signal::KILL).unwrap();
}

pub struct Output {
    pub code: Option<i32>,
    pub text: String,
}

impl Output {
    pub async fn of(mut command: Command) -> Self {
        let output = command.stdin(Stdio::null()).output().await.unwrap();
        let text = [output.stdout, output.stderr].concat();
        Self { code: output.status.code(), text: String::from_utf8(text).unwrap() }
    }
}

/// 各用例使用过的目录，用例名就是线程名。
static ROOTS: Mutex<Vec<(String, PathBuf)>> = Mutex::new(Vec::new());

/// 收回超时用例派生的进程，返回它的目录。已脱离的监管者不会随测试程序退出。
pub fn reclaim(test: &str) -> Vec<PathBuf> {
    let roots = ROOTS.lock().unwrap();
    let own = roots.iter().filter(|(name, _)| name == test).map(|(_, root)| root.clone());
    own.inspect(|root| reap(root)).collect()
}

/// 入口替身的记录，按先后顺序。
fn records(root: &Path, kind: &str) -> Vec<Value> {
    let text = fs::read_to_string(root.join("trace")).unwrap_or_default();
    // 末行可能还没有写完。
    text.split_inclusive('\n')
        .filter(|line| line.ends_with('\n'))
        .map(|line| serde_json::from_str::<Value>(line).unwrap()[kind].take())
        .filter(|entry| !entry.is_null())
        .collect()
}

/// 派生过的入口和监管者。
fn processes(root: &Path) -> Vec<u32> {
    let mut found: Vec<_> = records(root, "started")
        .iter()
        .flat_map(|worker| [&worker["pid"], &worker["supervisor"]].map(|pid| pid.as_u64().unwrap() as u32))
        .filter(|pid| *pid != 1)
        .collect();
    found.dedup();
    found
}

/// 结束派生过的进程。监管者先于入口，避免它再次拉起。
fn reap(root: &Path) {
    for pid in processes(root).into_iter().rev().filter(|pid| alive(*pid)) {
        kill(pid.into());
    }
}

/// 直接拨号的一条线路。
pub fn route(id: &str) -> Value {
    json!({"id": id, "endpointID": "exit", "kind": "tcp", "dialHost": "192.0.2.1", "dialPort": 57723})
}

/// 状态目录默认超过套接字地址的长度上限，并含有空格。
pub struct Fixture {
    pub root: PathBuf,
    pub state: PathBuf,
}

impl Fixture {
    pub fn new() -> Self {
        let root = std::env::temp_dir().join(format!("supervisor-{}", uuid::Uuid::new_v4()));
        let state = root.join("isolated state ".repeat(8).trim());
        fs::create_dir_all(&state).unwrap();
        ROOTS.lock().unwrap().push((thread::current().name().unwrap_or_default().to_owned(), root.clone()));
        Self { root, state }
    }

    pub fn file(&self, name: &str) -> PathBuf {
        self.state.join(name)
    }

    /// 状态目录中的文件名。
    pub fn files(&self) -> Vec<String> {
        let mut names: Vec<_> =
            fs::read_dir(&self.state).unwrap().map(|entry| entry.unwrap().file_name().into_string().unwrap()).collect();
        names.sort();
        names
    }

    pub fn log(&self, role: &str) -> String {
        fs::read_to_string(self.file(&format!("{role}.log"))).unwrap_or_default()
    }

    /// 运行中的进程由单独的线程写日志，可能晚于它对外的动作。
    pub async fn logged(&self, role: &str, text: &str) {
        eventually(text, async || self.log(role).contains(text).then_some(())).await;
    }

    /// 命令行启动的入口替身的参数。
    pub fn worker(&self, port: u16, behave: Value) -> Vec<String> {
        let trace = self.root.join("trace").into_os_string().into_string().unwrap();
        ["--port".into(), port.to_string(), "--trace".into(), trace, "--behave".into(), behave.to_string()].into()
    }

    /// 每一代入口的进程、参数和环境。
    pub fn workers(&self) -> Vec<Value> {
        records(&self.root, "started")
    }

    /// 入口收到的全部消息，按先后顺序。
    pub fn messages(&self) -> Vec<Value> {
        records(&self.root, "received")
    }

    /// 入口收到的某类消息。
    pub fn received(&self, kind: &str) -> Vec<Value> {
        self.messages().into_iter().filter(|message| message["type"] == kind).collect()
    }

    /// 执行一次 `daemon` 命令。
    pub async fn daemon(&self, args: &[&str]) -> Output {
        Output::of(self.command(args)).await
    }

    /// 先在同一个进程里执行一段 `sh` 脚本，改变 `daemon` 命令所处的环境。
    pub async fn daemon_after(&self, script: &str, args: &[&str]) -> Output {
        let mut command = Command::new("sh");
        command.args(["-c", &format!("{script} && exec \"$0\" daemon \"$@\"")]).arg(kernel().program).args(args);
        command.current_dir(&self.root);
        Output::of(command).await
    }

    pub fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(kernel().program);
        command.arg("daemon").args(args).current_dir(&self.root);
        command
    }

    /// 某个角色的归属参数。
    pub fn owner(&self, role: &'static str) -> [String; 4] {
        let pid_file = self.file(&format!("{role}.pid")).into_os_string().into_string().unwrap();
        ["--entry".into(), role.into(), "--pid-file".into(), pid_file]
    }

    /// 只有一条闲置线路的配置。替身从分流策略里读到自己的行为，监管者不解释它。
    pub fn setup(&self, port: u16, behave: Value) -> Setup {
        self.setup_with(port, behave, json!([route("route-1")]), "direct")
    }

    /// `routes` 都属于同一个出口，第一条是所选线路。
    pub fn setup_with(&self, port: u16, behave: Value, routes: Value, mode: &str) -> Setup {
        let trace = self.root.join("trace");
        let configuration = json!({
            "version": 2, "inbound": {"listenPort": port}, "endpoints": [{"id": "exit"}],
            "selection": {"routeID": routes[0]["id"]}, "routes": routes,
            "policy": {"mode": mode, "test": {"trace": trace, "behave": behave}},
        });
        let configuration = Configuration::parse(configuration).unwrap();
        Setup { configuration, components: Default::default(), network_id: Some("wifi/one".into()) }
    }

    pub fn start(&self, behave: Value) -> Launch {
        self.start_with(self.setup(0, behave))
    }

    pub fn start_with(&self, setup: Setup) -> Launch {
        Launch {
            state_dir: self.state.clone(),
            request_id: "start-1".into(),
            route_id: Plan::new(setup.configuration.clone()).unwrap().route_id().to_owned(),
            config_revision: "v1".into(),
            work: Work::Client(Box::new(setup)),
        }
    }

    pub async fn launch(&self) -> Value {
        launch(&kernel(), self.start(json!({})), &Abort::new()).await.unwrap()
    }

    pub fn control(&self, action: &str) -> Control {
        Control::new(Role::Client, self.state.clone(), action)
    }

    /// 针对 `expected` 的一个动作，内容放在 `name` 下。
    pub fn act_on(&self, expected: &Value, action: &str, name: &str, value: Value) -> Control {
        let details = [(name.to_owned(), value)].into_iter().collect();
        Control { expected: Some(expected.clone()), details, ..self.control(action) }
    }

    pub async fn send(&self, control: Control) -> Result<Value> {
        command(&kernel(), control, &Abort::new(), |_| {}).await
    }

    pub async fn snapshot(&self) -> Value {
        self.send(self.control("snapshot")).await.unwrap()
    }

    pub async fn stop(&self, expected: &Value) -> Result<Value> {
        self.send(Control { expected: Some(expected.clone()), ..self.control("stop") }).await
    }

    pub async fn until(&self, what: &str, ready: impl Fn(&Value) -> bool) -> Value {
        eventually(what, async || Some(self.snapshot().await).filter(&ready)).await
    }

    /// 确认没有遗留进程和归属记录。
    pub async fn finish(self) {
        eventually("全部进程退出", async || (!processes(&self.root).iter().any(|pid| alive(*pid))).then_some(())).await;
        let left: Vec<_> =
            self.files().into_iter().filter(|name| name.ends_with(".pid") || name.ends_with(".sock")).collect();
        assert!(left.is_empty(), "遗留 {left:?}");
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        // 用例中途失败时也不留下进程。
        reap(&self.root);
        let _ = fs::remove_dir_all(&self.root);
    }
}

/// 从状态文字中取出监听端口、监管者和入口的 PID。
pub fn running(text: &str) -> (u16, u32, u32) {
    let field = |prefix: &str| -> u32 {
        let rest = text.split_once(prefix).unwrap_or_else(|| panic!("没有就绪：{text}")).1;
        let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
        digits.parse().unwrap()
    };
    (field("运行中 监听 127.0.0.1:") as u16, field(" pid="), field(" child="))
}

pub fn recorded_pid(file: &Path) -> Option<u32> {
    read_pid(file).unwrap()
}
