//! 控制台一侧：驱动适配器进程，与应用启动它的方式相同。

use crate::{HOST, fixture, role::program, soon};
use rustix::process::{Pid, Signal, kill_process};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    env, fs,
    path::{Path, PathBuf},
    process::Stdio,
    sync::atomic::{AtomicU32, Ordering::Relaxed},
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines},
    process::{Child, ChildStdin, ChildStdout, Command},
};

/// 测试专用目录，丢弃时删除。目录名带空格，另放一份凭据。
pub struct Scratch(PathBuf);

impl Scratch {
    pub fn new() -> Self {
        static SERIAL: AtomicU32 = AtomicU32::new(0);
        let name = format!("wataru app-{}-{}", std::process::id(), SERIAL.fetch_add(1, Relaxed));
        let path = env::temp_dir().join(name);
        fs::create_dir(&path).unwrap();
        fs::create_dir(path.join("state")).unwrap();
        fs::write(path.join("测试凭据.token"), fixture::TOKEN).unwrap();
        Self(path)
    }

    pub fn path(&self) -> &Path {
        &self.0
    }

    pub fn state(&self) -> PathBuf {
        self.0.join("state")
    }

    pub fn token(&self) -> String {
        self.0.join("测试凭据.token").to_str().unwrap().to_owned()
    }

    /// 出口的身份，`changes` 覆盖其中的字段。
    pub fn identity(&self, changes: &Value) -> Value {
        let identity = json!({"id": "exit", "serverName": "localhost", "caFile": fixture::path("tls-ca.pem"), "tokenFile": self.token()});
        merge(identity, changes)
    }

    /// 只有一条通用 TCP 线路的运行配置。`changes` 覆盖业务配置的顶层字段，`inbound` 逐项覆盖。
    pub fn config(&self, exit: u16, changes: &Value) -> Value {
        let route = json!({"id": "tcp", "endpointID": "exit", "kind": "tcp", "dialHost": HOST, "dialPort": exit});
        let inbound = json!({"listenPort": 0, "connectTimeoutMs": 5000, "maxConnections": 64});
        let mut changes = changes.clone();
        let inbound = merge(inbound, &changes["inbound"].take().as_object().map_or(json!({}), |own| json!(own)));
        changes["inbound"] = inbound;
        let configuration = json!({
            "version": 2, "endpoints": [self.identity(&json!({}))], "routes": [route],
            "selection": {"routeID": "tcp", "policy": "locked"}, "policy": {"mode": "proxy"},
        });
        json!({"configuration": merge(configuration, &changes), "networkID": "other/test"})
    }
}

impl Default for Scratch {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for Scratch {
    /// 失败的用例可能还有后台实例在运行。监管者被强制结束后，入口自行退出。
    fn drop(&mut self) {
        let entries = fs::read_dir(self.state()).into_iter().flatten().flatten().map(|entry| entry.path());
        for record in entries.filter(|path| path.extension().is_some_and(|extension| extension == "pid")) {
            let pid = fs::read_to_string(record).ok().and_then(|text| text.trim().parse().ok());
            // 记录可能已经失效，进程号可能属于别的程序。
            let own = |pid: i32| program(pid.cast_unsigned()).is_some_and(|program| program.ends_with("wataru-core"));
            if let Some(pid) = pid.filter(|&pid| own(pid)).and_then(Pid::from_raw) {
                let _ = kill_process(pid, Signal::KILL);
            }
        }
        let _ = fs::remove_dir_all(&self.0);
    }
}

pub fn merge(mut base: Value, changes: &Value) -> Value {
    let target = base.as_object_mut().unwrap();
    for (key, value) in changes.as_object().unwrap() {
        target.insert(key.clone(), value.clone());
    }
    base
}

/// 适配器进程和它的两根管道。
pub struct Console {
    child: Child,
    input: Option<ChildStdin>,
    output: Lines<BufReader<ChildStdout>>,
    early: HashMap<String, Value>,
    serial: u32,
}

impl Console {
    /// `program` 是内核可执行文件，`state` 是状态目录的绝对路径。
    pub fn open(program: impl AsRef<Path>, state: &Path) -> Self {
        Self::spawn(program.as_ref(), state, &[])
    }

    /// 管理本机网络出口的适配器。
    pub fn exit(program: impl AsRef<Path>, state: &Path) -> Self {
        Self::spawn(program.as_ref(), state, &["--role", "server"])
    }

    fn spawn(program: &Path, state: &Path, role: &[&str]) -> Self {
        let mut child = Command::new(program)
            .args(["desktop".as_ref(), "--state-dir".as_ref(), state.as_os_str()])
            .args(role)
            // 终端里残留的设置不得影响控制台。
            .envs([("TUNNEL_PORT", "invalid"), ("TUNNEL_TOKEN_FILE", "unknown"), ("TUNNEL_TARGET", "bad")])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let input = child.stdin.take();
        let output = BufReader::new(child.stdout.take().unwrap()).lines();
        Self { child, input, output, early: HashMap::new(), serial: 0 }
    }

    pub async fn write(&mut self, id: &str, action: &str, extra: &Value) {
        let request = merge(json!({"requestID": id, "action": action}), extra);
        let input = self.input.as_mut().unwrap();
        input.write_all(format!("{request}\n").as_bytes()).await.unwrap();
        input.flush().await.unwrap();
    }

    /// 等到下一条应答开始写出，不读完整行。管道容量由系统决定。
    pub async fn wait_for_output(&mut self) {
        let bytes = soon(self.output.get_mut().fill_buf()).await.unwrap();
        assert!(!bytes.is_empty(), "适配器提前退出");
    }

    /// 关闭输入，相当于控制台退出。
    pub fn leave(&mut self) {
        self.input = None;
    }

    /// 先保存终态，进度交给当前等待者。
    async fn receive(&mut self) -> Option<Value> {
        let line = self.output.next_line().await.unwrap().expect("适配器提前退出");
        assert!(!line.contains(fixture::TOKEN), "应答包含凭据");
        let packet: Value = serde_json::from_str(&line).unwrap();
        if packet.get("outcome").is_some() {
            self.early.insert(packet["requestID"].as_str().unwrap_or_default().to_owned(), packet);
            return None;
        }
        Some(packet)
    }

    /// 等到指定检查的下一条目标进度；途中收到的终态仍可通过 `reply` 获取。
    pub async fn probe_stage(&mut self, id: &str, stage: &str) {
        soon(async {
            while !self.early.contains_key(id) {
                if let Some(packet) = self.receive().await
                    && packet["requestID"] == id
                    && packet["progress"]["stage"] == stage
                {
                    return;
                }
            }
            panic!("检查 {id} 未到达 {stage} 就结束");
        })
        .await
    }

    /// 指定请求的终态，途中其他请求的终态留待以后读取。
    pub async fn reply(&mut self, id: &str) -> Value {
        soon(async {
            loop {
                if let Some(reply) = self.early.remove(id) {
                    return reply;
                }
                self.receive().await;
            }
        })
        .await
    }

    pub async fn send(&mut self, action: &str, extra: Value) -> Value {
        self.serial += 1;
        let id = format!("request-{}", self.serial);
        self.write(&id, action, &extra).await;
        self.reply(&id).await
    }

    /// 必须成功的请求。
    pub async fn expect(&mut self, action: &str, extra: Value) -> Value {
        let mut reply = self.send(action, extra).await;
        assert_eq!(reply["outcome"], "succeeded", "{action}: {reply}");
        reply["data"].take()
    }

    /// 启动后台实例，`config` 须锁定在 `tcp` 线路。
    pub async fn start(&mut self, config: &Value) -> Value {
        self.expect("start", json!({"routeID": "tcp", "configRevision": "v1", "config": config})).await
    }

    pub async fn stop(&mut self) {
        let current = self.expect("snapshot", json!({})).await;
        assert_eq!(self.expect("stop", json!({"expected": current})).await["state"], "absent");
    }

    /// 离开并读完剩余应答，适配器随后正常退出。
    pub async fn close(mut self) {
        self.leave();
        soon(async { while let Ok(Some(_)) = self.output.next_line().await {} }).await;
        assert!(soon(self.child.wait()).await.unwrap().success());
    }
}
