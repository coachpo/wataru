//! 向系统查询连接的来源应用，并核验本机入口的监听进程。
//!
//! 查询经一个长期运行的助手，应答按查询的次序逐行返回。一条管道对应一代助手：任何一条应答超时或错型，整代作废。
//! 不能把迟到的结果交给后一个查询，也不能拿旧连接的进程身份重试。

use super::Owner;
use serde_json::{Map, Value, json};
use std::{
    cell::RefCell,
    collections::VecDeque,
    io,
    net::{Ipv4Addr, SocketAddr},
    path::{Path, PathBuf},
    process::Stdio,
    rc::{Rc, Weak},
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    process::{Child, ChildStdin, ChildStdout, Command},
    sync::{mpsc, oneshot},
    task::spawn_local,
};
use wataru_base::clock::{Tick, sleep};

const TIMEOUT: Duration = Duration::from_secs(2);
/// 助手失效之后的等待，毫秒。连续失效时逐次加倍，应答一次即复位。
const BACKOFF: f64 = 100.0;
const MAX_BACKOFF: f64 = 5_000.0;
/// 一次最多读取的应答字节数，与管道的容量相当。
const BATCH: usize = 64 * 1024;

/// 控制台核实过的监听进程。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Proof {
    pub pid: i32,
    pub opened_at: i64,
}

/// 归属查询助手。首次查询时才启动，丢弃时终止。
pub struct Owners {
    helper: Option<PathBuf>,
    timeout: Duration,
    now: Rc<dyn Fn() -> f64>,
    state: Rc<RefCell<State>>,
}

struct State {
    /// 当前这一代助手。
    active: Option<mpsc::UnboundedSender<Query>>,
    retry_at: f64,
    backoff: f64,
}

struct Query {
    line: String,
    kind: Kind,
    deadline: Tick,
    /// 整代作废时直接丢弃，等待的一方按查不到处理。
    answer: oneshot::Sender<Answer>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Identify,
    Verify,
}

enum Answer {
    Owner(Owner),
    Verified(bool),
}

impl Owners {
    /// 没有助手，或者路径不是绝对路径时，一律查不到。
    pub fn new(helper: Option<PathBuf>, now: Rc<dyn Fn() -> f64>) -> Self {
        let state = State { active: None, retry_at: 0.0, backoff: BACKOFF };
        let helper = helper.filter(|path| path.is_absolute());
        Self { helper, timeout: TIMEOUT, now, state: Rc::new(RefCell::new(state)) }
    }

    #[cfg(test)]
    pub fn with_timeout(self, timeout: Duration) -> Self {
        Self { timeout, ..self }
    }

    /// 发起这条连接的应用。查不到时各字段为空。
    pub async fn identify(&self, source: SocketAddr, target: SocketAddr, opened_at: i64) -> Owner {
        let query = json!({
            "srcIP": source.ip(), "srcPort": source.port(), "ip": target.ip(), "port": target.port(),
            "openedAtMs": opened_at,
        });
        match self.ask(&query, Kind::Identify).await {
            Some(Answer::Owner(owner)) => owner,
            _ => Owner::default(),
        }
    }

    /// 本机端口 `port` 的监听和已接受的这条连接是否都属于核实过的进程。`peer` 是连接在本端的端口。
    pub async fn verify(&self, proof: Proof, port: u16, peer: u16) -> bool {
        let query = json!({
            "verifyPID": proof.pid, "srcIP": Ipv4Addr::LOCALHOST, "srcPort": port,
            "ip": Ipv4Addr::LOCALHOST, "port": peer, "openedAtMs": proof.opened_at,
        });
        matches!(self.ask(&query, Kind::Verify).await, Some(Answer::Verified(true)))
    }

    async fn ask(&self, query: &Value, kind: Kind) -> Option<Answer> {
        let helper = self.helper.as_deref()?;
        let (answer, wait) = oneshot::channel();
        {
            let state = &mut *self.state.borrow_mut();
            if (self.now)() < state.retry_at {
                return None;
            }
            if state.active.is_none() {
                match self.start(helper) {
                    Ok(queries) => state.active = Some(queries),
                    Err(_) => {
                        state.failed((self.now)());
                        return None;
                    }
                }
            }
            let query = Query { line: format!("{query}\n"), kind, deadline: Tick::now() + self.timeout, answer };
            state.active.as_ref()?.send(query).ok()?;
        }
        wait.await.ok()
    }

    /// 启动新一代助手。它不继承会话的配置路径和其他环境变量。
    fn start(&self, helper: &Path) -> io::Result<mpsc::UnboundedSender<Query>> {
        let mut command = Command::new(helper);
        command.env_clear().env("PATH", "/usr/bin:/bin");
        command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).kill_on_drop(true);
        let mut child = {
            let _exclusive = crate::FORK.lock().expect("派生锁");
            command.spawn()?
        };
        let input = child.stdin.take().expect("标准输入是管道");
        let output = child.stdout.take().expect("标准输出是管道");
        let (queries, received) = mpsc::unbounded_channel();
        // 只持有弱引用：查询方离开后通道关闭，这一代随之结束。
        let (state, now) = (Rc::downgrade(&self.state), self.now.clone());
        let generation = Generation { _child: child, input, output, state, now };
        spawn_local(generation.run(received));
        Ok(queries)
    }
}

impl State {
    fn failed(&mut self, now: f64) {
        self.active = None;
        self.retry_at = now + self.backoff;
        self.backoff = (self.backoff * 2.0).min(MAX_BACKOFF);
    }
}

/// 一代助手。结束时终止进程，还没有应答的查询全部作废。
struct Generation {
    /// 丢弃即终止。
    _child: Child,
    input: ChildStdin,
    output: ChildStdout,
    state: Weak<RefCell<State>>,
    now: Rc<dyn Fn() -> f64>,
}

impl Generation {
    async fn run(mut self, mut queries: mpsc::UnboundedReceiver<Query>) {
        let mut pending = VecDeque::new();
        self.serve(&mut queries, &mut pending).await;
        // 先登记失效，再作废等待中的查询：它们恢复执行时必须已经看到退避。
        if let Some(state) = self.state.upgrade() {
            state.borrow_mut().failed((self.now)());
        }
    }

    /// 处理到助手失效或查询方离开。
    async fn serve(&mut self, queries: &mut mpsc::UnboundedReceiver<Query>, pending: &mut VecDeque<Query>) {
        let (mut unsent, mut received) = (Vec::new(), Vec::new());
        loop {
            let left = pending.front().map(|query: &Query| query.deadline.saturating_since(Tick::now()));
            // 已经到达的应答要在同一批里核对，不能因为缓冲太小而拆开。
            received.reserve(BATCH);
            tokio::select! {
                // 应答和期限同时就绪时以应答为准：进程停顿恢复后不能误判。
                biased;
                count = self.output.read_buf(&mut received) => {
                    if !count.is_ok_and(|count| count > 0) || !self.deliver(&mut received, pending) {
                        return;
                    }
                }
                query = queries.recv() => {
                    let Some(query) = query else { return };
                    // 写入管道之后必须按序消费应答，尚未提交的则可以直接撤回。
                    if query.answer.is_closed() {
                        continue;
                    }
                    unsent.extend_from_slice(query.line.as_bytes());
                    pending.push_back(query);
                }
                count = self.input.write(&unsent), if !unsent.is_empty() => {
                    let Ok(count) = count else { return };
                    unsent.drain(..count);
                }
                () = sleep(left.unwrap_or_default()), if left.is_some() => return,
            }
        }
    }

    /// 交付已经收全的应答。同一批里有一条多余或错型，说明管道已经错位，前面几条也不可信，一起作废。
    fn deliver(&self, received: &mut Vec<u8>, pending: &mut VecDeque<Query>) -> bool {
        let Some(end) = received.iter().rposition(|byte| *byte == b'\n') else { return true };
        let batch: Vec<u8> = received.drain(..=end).collect();
        let mut answers = Vec::new();
        for line in batch[..end].split(|byte| *byte == b'\n') {
            let Some(query) = pending.pop_front() else { return false };
            let Some(answer) = parse(line, query.kind) else { return false };
            if let Some(state) = self.state.upgrade() {
                state.borrow_mut().backoff = BACKOFF;
            }
            answers.push((query.answer, answer));
        }
        for (query, answer) in answers {
            let _ = query.send(answer);
        }
        true
    }
}

/// 一行应答。与查询的种类不符时没有结果。
fn parse(line: &[u8], kind: Kind) -> Option<Answer> {
    let row: Map<String, Value> = serde_json::from_slice(line).ok()?;
    let verified = row.get("verified");
    if kind == Kind::Verify {
        return verified?.as_bool().filter(|_| row.len() == 1).map(Answer::Verified);
    }
    let text = |field: &str| row.get(field).and_then(Value::as_str).map(str::to_owned);
    let is_text = |field: &str| row.get(field).is_none_or(Value::is_string);
    if verified.is_some() || !is_text("process") || !is_text("bundle") {
        return None;
    }
    let origin_status = text("originStatus");
    // 来源不明或属于转发器时，其余字段不可采信。
    if let Some("unknown" | "forwarder") = origin_status.as_deref() {
        return Some(Answer::Owner(Owner { origin_status, ..Owner::default() }));
    }
    Some(Answer::Owner(Owner {
        process: text("process"),
        bundle: text("bundle"),
        pid: row.get("pid").and_then(Value::as_i64),
        process_path: text("processPath"),
        signing_id: text("signingID"),
        parent_bundle: text("parentBundle"),
        app_name: text("appName"),
        origin_status,
    }))
}
