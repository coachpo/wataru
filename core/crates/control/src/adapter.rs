//! 控制台与内核之间的请求处理。
//!
//! 控制台启动本进程并经匿名管道收发逐行 JSON，不监听网络端口，也不读取其他工具的配置。每个请求
//! 独立执行，可以按 `requestID` 取消；标准输入关闭表示控制台离开，所有未完成的请求随之取消。

use crate::{
    output::Output,
    preflight::{Endpoint, LaunchConfig, field, preflight},
};
use serde::{Deserialize, de::DeserializeOwned};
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
use wataru_base::{
    Abort, Fault, Result,
    fault::ABORTED,
    log::{fail, guard_panics},
    profile::CloudflareRoute,
};
use wataru_fetch::Https;
use wataru_policy::{Policy, PolicyProfile, Request as Target, database};
use wataru_supervisor::{Command, Kernel, Launch, command, launch};
use wataru_transports::{Program, cloudflare, uu};

const USAGE: &str = "用法: wataru-core desktop --state-dir <绝对路径>（供 macOS 控制台通过标准输入调用）";

struct Context {
    kernel: Kernel,
    guard: Program,
    state_dir: PathBuf,
    output: Output,
    running: Mutex<HashMap<String, Abort>>,
}

/// 角色入口。
pub fn main(kernel: Kernel, guard: Program, args: Vec<String>) -> ! {
    let state_dir = match &args[..] {
        [flag, dir] if flag == "--state-dir" && Path::new(dir).is_absolute() => PathBuf::from(dir),
        _ => {
            eprintln!("{USAGE}");
            std::process::exit(1);
        }
    };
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
        let output = Output::start();
        let context = Arc::new(Context { kernel, guard, state_dir, output, running: Mutex::default() });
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
struct Request {
    id: String,
    action: String,
    body: Value,
}

impl Request {
    fn read<T: DeserializeOwned>(&self, key: &str) -> Result<T> {
        T::deserialize(&self.body[key]).map_err(|error| Fault::plain(format!("控制请求缺少或无法识别 {key}：{error}")))
    }

    fn text(&self, key: &str) -> Option<&str> {
        self.body[key].as_str()
    }

    fn value(&self, key: &str) -> Option<Value> {
        self.body.get(key).filter(|value| !value.is_null()).cloned()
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
        let progress = |data: Value| self.output.send(&json!({"requestID": request.id, "progress": data}));
        match request.action.as_str() {
            "runtime" => Ok(json!({"version": self.verify_kernel(signal).await?})),
            "identity" => {
                request.read::<Endpoint>("identity")?.check()?;
                Ok(json!({}))
            }
            "preflight" => {
                self.verify_kernel(signal).await?;
                let config: LaunchConfig = request.read("config")?;
                signal.attempt(Box::pin(preflight(&config, &self.rules_file()))).await?;
                Ok(confirmation(&config))
            }
            "start" => self.start(request, signal).await,
            "uu" => {
                #[derive(Deserialize)]
                #[serde(rename_all = "camelCase")]
                struct Operation {
                    command: String,
                    #[serde(default)]
                    helper: String,
                    #[serde(default)]
                    state_dir: String,
                }
                let Operation { command, helper, state_dir } = request.read("uu")?;
                let command = match command.as_str() {
                    "login" => uu::Command::Login,
                    "devices" => uu::Command::Devices,
                    "logout" => uu::Command::Logout,
                    "status" => uu::Command::Status,
                    _ => return Err(Fault::plain("未知 UU 操作")),
                };
                uu::run(&helper, &state_dir, command, signal, progress).await
            }
            "cloudflareLogin" => {
                let route: CloudflareRoute = request.read("cloudflare")?;
                cloudflare::login(&self.guard, &route, signal).await?;
                Ok(json!({}))
            }
            "policyPreview" => self.preview(request),
            "updateRules" => self.update_rules(signal).await,
            "networkChanged" | "clearLearning" | "snapshot" | "stop" | "probe" => {
                command(&self.kernel, self.command(request, &request.action), signal, progress).await
            }
            _ => Err(Fault::plain("未知控制操作")),
        }
    }

    fn rules_file(&self) -> PathBuf {
        self.state_dir.join("rules.json")
    }

    fn command(&self, request: &Request, action: &str) -> Command {
        Command {
            state_dir: self.state_dir.clone(),
            action: action.to_owned(),
            expected: request.value("expected"),
            probe: request.value("probe"),
            cursor: request.value("cursor"),
            network_id: request.text("networkID").map(str::to_owned),
        }
    }

    /// 应用包可能在本进程运行期间被替换。启动后台实例之前确认磁盘上的内核仍可执行，并且版本一致。
    async fn verify_kernel(&self, signal: &Abort) -> Result<String> {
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

    async fn start(&self, request: &Request, signal: &Abort) -> Result<Value> {
        self.verify_kernel(signal).await?;
        let config: LaunchConfig = request.read("config")?;
        let prepared = signal.attempt(Box::pin(preflight(&config, &self.rules_file()))).await?;
        let identifier = |key: &str| request.text(key).unwrap_or_default().to_owned();
        let settings = Launch {
            state_dir: self.state_dir.clone(),
            request_id: request.id.clone(),
            route_id: identifier("routeID"),
            config_revision: identifier("configRevision"),
            args: prepared.args,
            network: Some(prepared.network),
        };
        let snapshot = launch(&self.kernel, settings, signal).await?;
        let Some(reason) = signal.reason() else { return Ok(snapshot) };
        // 交接与取消同时发生：已经接管的实例由本次请求负责停止。
        let stop = Command { expected: Some(snapshot), ..self.command(request, "stop") };
        command(&self.kernel, stop, &Abort::new(), |_| {}).await?;
        Err(reason)
    }

    fn preview(&self, request: &Request) -> Result<Value> {
        let profile: PolicyProfile = request.value("policy").unwrap_or_else(|| json!({})).into();
        let policy = Policy::new(&profile, &database::read_database(Some(&self.rules_file()))?)?;
        let host = request.text("host").filter(|host| !host.is_empty());
        let decision =
            host.map(|host| policy.decide(&Target { host: Some(host), app: request.text("app"), ..Target::default() }));
        let mut answer = Map::from_iter([
            ("version".to_owned(), policy.version().into()),
            ("conflicts".to_owned(), policy.conflicts().into()),
        ]);
        if let Some(decision) = decision.transpose()? {
            answer.insert("decision".to_owned(), json!(decision));
        }
        Ok(answer.into())
    }

    async fn update_rules(&self, signal: &Abort) -> Result<Value> {
        let updated = database::update_database(&self.rules_file(), &Https::default(), signal).await?;
        let run = |action: &str, expected: Option<Value>| {
            let request = Command {
                state_dir: self.state_dir.clone(),
                action: action.to_owned(),
                expected,
                probe: None,
                cursor: None,
                network_id: None,
            };
            command(&self.kernel, request, signal, |_| {})
        };
        let current = run("snapshot", None).await?;
        if current["state"] == "listening" {
            run("reloadRules", Some(current)).await?;
        }
        Ok(json!({"version": updated.version()}))
    }
}

/// 控制台据此确认内核理解了所选的入口方式和线路。
fn confirmation(config: &LaunchConfig) -> Value {
    let uu = config.uu.as_ref();
    let uu = uu.map(|uu| json!({"deviceID": uu.device_id, "exitHost": uu.exit_host, "exitPort": uu.exit_port}));
    let cloudflare = config.cloudflare.as_ref().map(|route| json!({"hostname": route.hostname}));
    let mut answer = json!({
        "fixedTarget": config.fixed_target, "uu": uu, "cloudflare": cloudflare,
        "selectedRouteID": config.selected_route_id,
    });
    answer.as_object_mut().expect("字面量是对象").retain(|_, value| !value.is_null());
    answer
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
