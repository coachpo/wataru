//! 控制台与内核之间的请求处理。
//!
//! 控制台启动本进程并经匿名管道收发逐行 JSON，不监听网络端口，也不读取其他工具的配置。每个请求
//! 独立执行，可以按 `requestID` 取消；标准输入关闭表示控制台离开，所有未完成的请求随之取消。

use crate::{output::Output, preflight::field};
use serde::de::DeserializeOwned;
use serde_json::{Map, Value, json};
use std::{
    collections::HashMap,
    env,
    io::{self, BufRead},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    thread,
};
use tokio::{process::Command as Process, sync::mpsc, task::JoinSet};
use wataru_base::{Abort, Fault, Result, fault::ABORTED};
use wataru_process::log::{fail, guard_panics};
use wataru_supervisor::{Command, Kernel, Launch, Role, Work, command, launch};
use wataru_transports::Program;

const USAGE: &str =
    "用法: wataru-core desktop --state-dir <绝对路径> [--role server]（供 macOS 控制台通过标准输入调用）";

pub struct Context {
    pub kernel: Kernel,
    pub guard: Program,
    pub role: Role,
    pub state_dir: PathBuf,
    output: Output,
    running: Mutex<HashMap<String, Abort>>,
}

/// 角色入口。
pub fn main(kernel: Kernel, guard: Program, args: Vec<String>) -> ! {
    let args: Vec<_> = args.iter().map(String::as_str).collect();
    let (state_dir, role) = match args[..] {
        ["--state-dir", dir] => (dir, Role::Client),
        ["--state-dir", dir, "--role", "server"] => (dir, Role::Server),
        _ => ("", Role::Client),
    };
    if !Path::new(state_dir).is_absolute() {
        eprintln!("{USAGE}");
        std::process::exit(1);
    }
    guard_panics();
    for (name, _) in env::vars_os() {
        let text = name.to_string_lossy();
        if text.starts_with("TUNNEL_") || text.starts_with("WATARU_") {
            // SAFETY: 此时还没有启动任何线程。
            unsafe { env::remove_var(&name) };
        }
    }
    // 只用一个线程，理由与监管者相同：另一线程恰好同时派生进程，会让它继承尚未设好 CLOEXEC 的描述符。
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build();
    runtime.unwrap_or_else(|error| fail(error)).block_on(async {
        let (output, running) = (Output::start(), Mutex::default());
        let context = Arc::new(Context { kernel, guard, role, state_dir: state_dir.into(), output, running });
        serve(&context).await;
        // 取消的启动要等它派生的进程退出，才能确认没有留下实例。
        context.output.flushed().await;
    });
    std::process::exit(0)
}

/// 标准输入用独立线程读取：阻塞的读取不能拖住取消和退出。
fn read_lines() -> mpsc::UnboundedReceiver<String> {
    let (sender, lines) = mpsc::unbounded_channel();
    let read = move || {
        for line in io::stdin().lock().lines() {
            if line.is_ok_and(|line| sender.send(line).is_ok()) {
                continue;
            }
            return;
        }
    };
    thread::Builder::new().name("input".into()).spawn(read).expect("无法启动输入线程");
    lines
}

async fn serve(context: &Arc<Context>) {
    let mut lines = read_lines();
    let mut tasks = JoinSet::new();
    loop {
        let line = tokio::select! {
            line = lines.recv() => line,
            () = context.output.closed() => None,
            Some(_) = tasks.join_next() => continue,
        };
        let Some(line) = line else { break };
        context.accept(&line, &mut tasks);
    }
    for signal in context.running.lock().expect("请求登记锁").values() {
        signal.abort(Fault::aborted("操作已取消"));
    }
    while tasks.join_next().await.is_some() {}
}

/// 控制台发来的一个请求。各项内容按操作取用。
pub struct Request {
    pub id: String,
    pub action: String,
    pub body: Value,
}

impl Request {
    pub fn read<T: DeserializeOwned>(&self, key: &str) -> Result<T> {
        T::deserialize(&self.body[key]).map_err(|error| Fault::plain(format!("控制请求缺少或无法识别 {key}：{error}")))
    }

    pub fn text(&self, key: &str) -> &str {
        self.body[key].as_str().unwrap_or_default()
    }

    pub fn value(&self, key: &str) -> Option<Value> {
        self.body.get(key).filter(|value| !value.is_null()).cloned()
    }

    pub fn is_on(&self, key: &str) -> bool {
        self.body[key] == true
    }
}

impl Context {
    fn accept(self: &Arc<Self>, line: &str, tasks: &mut JoinSet<()>) {
        let refuse = |message: &str| {
            let error = json!({"code": "ERR_REQUEST", "message": message});
            self.output.send(&json!({"outcome": "failed", "error": error}));
        };
        let Ok(body) = serde_json::from_str::<Value>(line) else { return refuse("控制请求格式错误") };
        let Some(id) = body["requestID"].as_str().filter(|id| !id.is_empty()).map(str::to_owned) else {
            return refuse("缺少请求标识");
        };
        let action = body["action"].as_str().unwrap_or_default().to_owned();
        if action == "cancel" {
            if let Some(signal) = self.running.lock().expect("请求登记锁").get(&id) {
                signal.abort(Fault::aborted("操作已取消"));
            }
            return;
        }
        let signal = Abort::new();
        self.running.lock().expect("请求登记锁").insert(id.clone(), signal.clone());
        let (this, request) = (self.clone(), Request { id, action, body });
        tasks.spawn(async move {
            // 停止和取消不排队。只有延后的快照需要持有名额到应答入队。
            let turn = match request.action.as_str() {
                "stop" => Ok(None),
                "snapshot" => signal.run(this.output.snapshot_turn()).await,
                _ => signal.run(this.output.ready()).await.map(|()| None),
            };
            let reply = |result| this.output.send(&answer(&request, &signal, result));
            match turn {
                Ok(_turn) => reply(this.perform(&request, &signal).await),
                Err(reason) => reply(Err(reason)),
            }
            this.running.lock().expect("请求登记锁").remove(&request.id);
        });
    }

    async fn perform(&self, request: &Request, signal: &Abort) -> Result<Value> {
        match (request.action.as_str(), self.role) {
            ("runtime", _) => Ok(json!({"version": self.verify_kernel(signal).await?})),
            ("snapshot" | "stop", _) => self.command(request, Map::new(), signal).await,
            (_, Role::Client) => self.client(request, signal).await,
            (_, Role::Server) => self.exit(request, signal).await,
        }
    }

    /// 请求的进度。
    pub fn progress(&self, request: &Request, data: Value) {
        self.output.send(&json!({"requestID": request.id, "progress": data}));
    }

    /// 把同名的动作转给监管者。
    pub async fn command(&self, request: &Request, details: Map<String, Value>, signal: &Abort) -> Result<Value> {
        let command_ = Command {
            expected: request.value("expected"),
            cursor: request.value("cursor"),
            details,
            ..Command::new(self.role, self.state_dir.clone(), &request.action)
        };
        command(&self.kernel, command_, signal, |data| self.progress(request, data)).await
    }

    /// 应用包可能在本进程运行期间被替换。启动后台实例之前确认磁盘上的内核仍可执行，并且版本一致。
    pub async fn verify_kernel(&self, signal: &Abort) -> Result<String> {
        let broken = || Fault::new("ERR_CORE", "内置内核无法运行，请重新安装应用。").with_field("corePath");
        let mut process = Process::new(&self.kernel.program);
        process.arg("version").kill_on_drop(true);
        let output = signal.run(process.output()).await?.map_err(|_| broken())?;
        let version = String::from_utf8_lossy(&output.stdout).trim().to_owned();
        if !output.status.success() || version.is_empty() {
            return Err(broken());
        }
        if version != env!("CARGO_PKG_VERSION") {
            return Err(Fault::new("ERR_CORE", "应用已更新，请退出后重新打开 Wataru。").with_field("corePath"));
        }
        Ok(version)
    }

    /// 启动后台实例，返回它监听之后的快照。`work` 须已通过预检。
    pub async fn launch(&self, request: &Request, work: Work, signal: &Abort) -> Result<Value> {
        let settings = Launch {
            state_dir: self.state_dir.clone(),
            request_id: request.id.clone(),
            route_id: request.text("routeID").to_owned(),
            config_revision: request.text("configRevision").to_owned(),
            work,
        };
        // launch 持有本次监管进程，在交接前裁决取消。此后直到应答入队、注销请求，适配器
        // 不再让出主线程；交接后的取消由控制台按实际归属处理。
        launch(&self.kernel, settings, signal).await
    }
}

fn answer(request: &Request, signal: &Abort, result: Result<Value>) -> Value {
    let fault = match result {
        Ok(data) => return json!({"requestID": request.id, "outcome": "succeeded", "data": data}),
        Err(fault) => fault,
    };
    let (outcome, code) = match fault.code() {
        code if fault.unknown => ("unknown", code),
        _ if signal.is_aborted() => ("cancelled", ABORTED),
        code => ("failed", code),
    };
    let code = if code.is_empty() { "ERR_CONTROL" } else { code };
    let fault = match startup_problem(code).filter(|_| request.action == "start") {
        Some(problem) => problem,
        None => fault.clone(),
    };
    let mut error = json!({
        "code": code, "message": fault.to_string(), "field": fault.field,
        "capability": fault.capability, "routeID": fault.route_id,
    });
    error.as_object_mut().expect("字面量是对象").retain(|_, value| !value.is_null());
    json!({"requestID": request.id, "outcome": outcome, "error": error})
}

/// 监听失败的错误来自入口进程，只有错误码。换成能指到设置项的说明。
fn startup_problem(code: &str) -> Option<Fault> {
    Some(match code {
        "EADDRINUSE" => field("listenPort", "端口已被占用，请修改本地监听端口。"),
        "EADDRNOTAVAIL" => field("listenHost", "本机无法绑定此地址，请修改监听地址。"),
        "ENOTFOUND" | "EAI_AGAIN" | "EAI_FAIL" => field("listenHost", "无法解析本地监听地址，请检查监听地址。"),
        "ERR_SELF" => field("dialPort", "转发地址指向本地监听，请修改转发端口。"),
        _ => return None,
    })
}
