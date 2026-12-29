//! 控制台向桌面监管者发出的请求。

use crate::{
    Kernel, Role,
    channel::{LIMIT, STOP_LIMIT},
    instance::Identity,
    journal::{Cursor, Journal},
    launch::cancelled,
    session::absent,
};
use serde_json::{Map, Value, json};
use std::{io, path::PathBuf, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::UnixStream,
};
use wataru_base::{Abort, Fault, Result, clock::within};
use wataru_process::instance;

/// 检查期间每条进度重新计时。
const PROBE_LIMIT: Duration = Duration::from_secs(85);

/// 一条控制请求。`action` 之外的字段按动作取用，没有给出的不发送。
pub struct Command {
    pub role: Role,
    pub state_dir: PathBuf,
    /// `snapshot`、`stop`，以及只用于入口的 `probe`、`apply`、`checkRoute`、`disconnect`、`networkChanged`、
    /// `clearLearning` 和 `reloadRules`。
    pub action: String,
    /// 除 `snapshot` 外都要给出最近一次快照，实例已变化时以 `ERR_CONFLICT` 拒绝。
    pub expected: Option<Value>,
    /// 上次快照的 `cursor`，只取之后的事件。
    pub cursor: Option<Value>,
    /// 动作自己的内容，例如 `probe` 或 `networkID`，原样发给监管者。
    pub details: Map<String, Value>,
}

impl Command {
    /// 没有其他内容的一条请求。
    pub fn new(role: Role, state_dir: PathBuf, action: &str) -> Self {
        Self { role, state_dir, action: action.to_owned(), expected: None, cursor: None, details: Map::new() }
    }
}

/// 执行一条控制请求并返回应答数据，期间的检查进度交给 `on_progress`。
///
/// 错误带 `unknown` 时无法确定动作是否已经发生，调用方要先核对实例。取消会断开连接，监管者据此撤销
/// 正在进行的检查。
pub async fn command(
    kernel: &Kernel,
    command: Command,
    signal: &Abort,
    on_progress: impl FnMut(Value),
) -> Result<Value> {
    if signal.is_aborted() {
        return Err(cancelled());
    }
    let identity = Identity::desktop(kernel, command.role, &command.state_dir)?;
    let missing = || match command.action.as_str() {
        "snapshot" => {
            let cursor = command.cursor.as_ref().and_then(Cursor::parse);
            Ok(absent(&Journal::open(&command.state_dir, command.role), cursor.as_ref()))
        }
        _ => Err(Fault::new("ERR_CONFLICT", "监听已停止，请刷新后再试")),
    };
    let pid = match instance::read_pid(&identity.pid_file) {
        Ok(Some(pid)) => pid,
        Ok(None) => return missing(),
        Err(fault) => return Err(unknown(fault, "无法访问监管通道")),
    };
    let stream = match instance::connect(&identity.pid_file, pid) {
        Ok(stream) => stream,
        // 只有明确没有监听者，且记录没有换成别的实例，才能当作已停止。
        Err(error) if instance::is_absent(&error) && is_current(&identity, pid) => return missing(),
        Err(error) => return Err(lost(error)),
    };
    let limit = match command.action.as_str() {
        "probe" => PROBE_LIMIT,
        "stop" => STOP_LIMIT,
        _ => LIMIT,
    };
    let request = request(&identity, command);
    signal.run(exchange(stream, request, limit, on_progress)).await.unwrap_or_else(|_| Err(cancelled()))
}

fn is_current(identity: &Identity, pid: u32) -> bool {
    instance::read_pid(&identity.pid_file).is_ok_and(|current| current == Some(pid))
}

fn unknown(fault: Fault, message: &'static str) -> Fault {
    fault.or_code("ERR_CONTROL").with_message(message).unknown()
}

fn lost(error: io::Error) -> Fault {
    unknown(error.into(), "无法联系监管进程")
}

fn request(identity: &Identity, command: Command) -> String {
    let mut fields = Map::new();
    fields.insert("entry".into(), json!(identity.entry));
    fields.insert("pidFile".into(), json!(identity.pid_file.to_string_lossy()));
    fields.insert("action".into(), json!(command.action));
    let optional = [("expected", command.expected), ("cursor", command.cursor)];
    fields.extend(optional.into_iter().filter_map(|(name, value)| Some((name.to_owned(), value?))));
    fields.extend(command.details);
    format!("{}\n", Value::Object(fields))
}

async fn exchange(
    mut stream: UnixStream,
    request: String,
    limit: Duration,
    mut on_progress: impl FnMut(Value),
) -> Result<Value> {
    let late = || Fault::timed_out("监管通信超时").unknown();
    within(limit, stream.write_all(request.as_bytes())).await.ok_or_else(late)?.map_err(lost)?;
    // 写方向保持打开：提前关闭表示放弃这次请求。
    let mut stream = BufReader::new(stream);
    loop {
        let mut line = Vec::new();
        within(limit, stream.read_until(b'\n', &mut line)).await.ok_or_else(late)?.map_err(lost)?;
        if line.last() != Some(&b'\n') {
            return Err(Fault::new("ERR_CONTROL", "未收到完整监管应答").unknown());
        }
        let mut frame = serde_json::from_slice::<Map<String, Value>>(&line).unwrap_or_default();
        if let Some(progress) = frame.remove("progress") {
            on_progress(progress);
        } else if let Some(error) = frame.remove("error") {
            return Err(refusal(&error));
        } else {
            return frame.remove("data").ok_or_else(|| Fault::new("ERR_CONTROL", "监管应答无法识别").unknown());
        }
    }
}

fn refusal(error: &Value) -> Fault {
    let text = |name: &str| error[name].as_str().unwrap_or_default().to_owned();
    let mut fault = Fault::new(text("code"), text("message"));
    if let Some(id) = error["routeID"].as_str() {
        fault = fault.with_route(id);
    }
    if error["unknown"] == true { fault.unknown() } else { fault }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::Directory;
    use std::fs;
    use tokio::{io::AsyncReadExt, net::UnixListener};
    use wataru_base::clock::{Tick, sleep};

    fn kernel() -> Kernel {
        Kernel { program: "/core/wataru-core".into(), directory: "/core".into(), identity: || Value::Null }
    }

    fn snapshot(directory: &Directory) -> Command {
        Command::new(Role::Client, directory.path().into(), "snapshot")
    }

    #[tokio::test(start_paused = true)]
    async fn stop_waits_for_the_actual_cleanup_result() {
        let directory = Directory::new("desktop-stop");
        let pid = std::process::id();
        fs::write(directory.path().join("client.pid"), pid.to_string()).unwrap();
        let listener = UnixListener::bind(directory.path().join(format!(".wataru-{pid}.sock"))).unwrap();
        let supervisor = async {
            let mut stream = listener.accept().await.unwrap().0;
            let mut request = [0; 1024];
            let length = stream.read(&mut request).await.unwrap();
            assert_eq!(serde_json::from_slice::<Value>(&request[..length]).unwrap()["action"], "stop");
            sleep(Duration::from_secs(15)).await;
            let error = json!({
                "code": "ERR_CLOUDFLARE_CLEANUP", "message": "未确认回收", "routeID": "cf", "unknown": true,
            });
            let _ = stream.write_all(format!("{{\"error\":{error}}}\n").as_bytes()).await;
        };
        let (kernel, signal) = (kernel(), Abort::new());
        let request = Command { action: "stop".into(), ..snapshot(&directory) };
        let (reply, ()) = tokio::join!(command(&kernel, request, &signal, |_| {}), supervisor);
        let fault = reply.unwrap_err();
        assert_eq!(fault.code(), "ERR_CLOUDFLARE_CLEANUP");
        assert_eq!(fault.route_id.as_deref(), Some("cf"));
        assert!(fault.unknown);
    }

    #[tokio::test(start_paused = true)]
    async fn every_progress_frame_restarts_the_limit() {
        let directory = Directory::new("command-limit");
        let pid = std::process::id();
        fs::write(directory.path().join("client.pid"), format!("{pid}\n")).unwrap();
        let listener = UnixListener::bind(directory.path().join(format!(".wataru-{pid}.sock"))).unwrap();
        for (action, limit, steps) in [("snapshot", 8, 0), ("probe", 85, 3)] {
            let supervisor = async {
                let mut stream = listener.accept().await.unwrap().0;
                let mut request = [0; 1024];
                let length = stream.read(&mut request).await.unwrap();
                let request: Value = serde_json::from_slice(&request[..length]).unwrap();
                assert_eq!((&request["entry"], &request["action"]), (&json!("/core/client.js"), &json!(action)));
                assert_eq!(request.as_object().unwrap().len(), 3, "没有给出的字段不发送");
                for step in 0..steps {
                    sleep(Duration::from_secs(limit - 1)).await;
                    stream.write_all(format!("{{\"progress\":{step}}}\n").as_bytes()).await.unwrap();
                }
                // 放弃等待的调用方会断开连接。
                assert_eq!(stream.read(&mut [0]).await.unwrap(), 0);
            };
            let mut progress = Vec::new();
            let (kernel, signal) = (kernel(), Abort::new());
            let request = Command { action: action.into(), ..snapshot(&directory) };
            let started = Tick::now();
            let ask = async {
                let late = command(&kernel, request, &signal, |step| progress.push(step)).await.unwrap_err();
                (late, started.elapsed())
            };
            let ((late, waited), ()) = tokio::join!(ask, supervisor);
            assert_eq!((late.code(), late.unknown, late.to_string().as_str()), ("ETIMEDOUT", true, "监管通信超时"));
            assert_eq!(waited, Duration::from_secs((limit - 1) * steps + limit), "{action}");
            assert_eq!(progress, (0..steps).map(Value::from).collect::<Vec<_>>());
        }
    }

    #[tokio::test]
    async fn an_absent_instance_still_shows_its_events() {
        let directory = Directory::new("command-absent");
        let events = "{\"supervisorID\":\"A\",\"seq\":1}\n{\"supervisorID\":\"A\",\"seq\":2}\n";
        fs::write(directory.path().join("client.events.ndjson"), events).unwrap();
        let (kernel, signal) = (kernel(), Abort::new());
        let read = Command { cursor: Some(json!({"supervisorID": "A", "seq": 1})), ..snapshot(&directory) };
        let current = command(&kernel, read, &signal, |_| {}).await.unwrap();
        assert_eq!(current["events"], json!([{"supervisorID": "A", "seq": 2}]));
        assert_eq!((&current["state"], &current["gap"]), (&json!("absent"), &json!(false)));

        // 失效记录留给下次启动清理，查询只读。
        fs::write(directory.path().join("client.pid"), std::process::id().to_string()).unwrap();
        assert_eq!(command(&kernel, snapshot(&directory), &signal, |_| {}).await.unwrap()["state"], "absent");
        let stop = Command { action: "stop".into(), ..snapshot(&directory) };
        assert_eq!(command(&kernel, stop, &signal, |_| {}).await.unwrap_err().code(), "ERR_CONFLICT");
        assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 2);

        signal.abort(Fault::timed_out("其他原因"));
        let cancelled = command(&kernel, snapshot(&directory), &signal, |_| {}).await.unwrap_err();
        assert_eq!((cancelled.code(), cancelled.unknown), ("ABORT_ERR", false));
    }
}
