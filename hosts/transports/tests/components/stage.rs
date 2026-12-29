//! 假组件及其调度。
//!
//! 假组件是真实的子进程：脚本以木偶角色重新执行测试程序，它连回用例持有的 Unix 套接字，逐条执行指令，
//! 并报告自己读到的标准输入。用例因此能精确安排先后，不靠等待时间。套接字关闭时木偶立即退出，失败的用例
//! 不会留下进程。

use rustix::{
    io::Errno,
    process::{Pid, Signal, WaitId, WaitIdOptions, kill_process, test_kill_process, waitid},
};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, VecDeque},
    env, fs,
    io::{self, BufRead, Read, Write},
    net::{Ipv4Addr, TcpListener as StdTcpListener},
    os::{fd::AsFd, unix::net::UnixStream as StdUnixStream},
    path::PathBuf,
    process::{Command, Stdio, exit},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU32, Ordering},
        mpsc,
    },
    thread,
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader, Lines},
    net::{
        TcpStream, UnixListener,
        unix::{OwnedReadHalf, OwnedWriteHalf},
    },
    process::Child,
    sync::watch,
};
use wataru_config::RouteStatus;
use wataru_process::ipc;
use wataru_transports::{Carrier, Line, Pool, Program, cloudflare, uu};

/// 失败时才会等满的上限。
const PATIENCE: Duration = Duration::from_secs(30);

pub async fn soon<T>(work: impl Future<Output = T>) -> T {
    tokio::time::timeout(PATIENCE, work).await.expect("等待超时")
}

/// 产品守卫，由测试程序自己充当。
pub fn guard() -> Program {
    let args = ["role", "--exact", "--nocapture", "--", "guard"];
    Program { path: env::current_exe().unwrap(), args: args.map(Into::into).into() }
}

/// 一个用例的临时目录。路径带空格，检查各处没有经过 shell 拼接。
pub struct Stage(PathBuf);

impl Stage {
    pub fn new() -> Self {
        static COUNT: AtomicU32 = AtomicU32::new(0);
        let name = format!("wataru {}-{}", std::process::id(), COUNT.fetch_add(1, Ordering::Relaxed));
        let root = env::temp_dir().join(name);
        fs::create_dir(&root).unwrap();
        Self(root)
    }

    pub fn path(&self, name: &str) -> String {
        self.0.join(name).into_os_string().into_string().unwrap()
    }

    /// 写出一个可执行脚本。
    ///
    /// 由子进程写入：并行的用例正在创建进程时，本进程持有的可写描述符会让紧接着的执行报 `ETXTBSY`。
    /// macOS 首次执行一个新文件时要先检查它，全系统逐个进行，排队可能超过被测的期限，因此先空跑一次。
    pub fn script(&self, name: &str, body: &str) -> String {
        let path = self.path(name);
        let text = format!("#!/bin/sh\n[ \"$1\" = --warm-up ] && exit\n{body}\n");
        let write = "printf %s \"$1\" > \"$0\" && chmod 755 \"$0\" && \"$0\" --warm-up";
        let status = Command::new("/bin/sh").args(["-c", write, &path, &text]).status().unwrap();
        assert!(status.success());
        path
    }

    /// 可以多次启动的假组件。`setup` 是启动木偶之前执行的 sh 语句。
    pub fn fake(&self, name: &str, setup: &str) -> Fake {
        let socket = self.path(&format!("{name}.sock"));
        let calls = UnixListener::bind(&socket).unwrap();
        let program = env::current_exe().unwrap();
        let program = program.to_str().unwrap();
        let body = format!("{setup}\nexec '{program}' role --exact --nocapture -- puppet '{socket}' \"$@\"");
        Fake { path: self.script(name, &body), calls }
    }

    /// 能通过离线预检的假 cloudflared。
    pub fn cloudflared(&self, name: &str, setup: &str) -> Fake {
        let version = "[ \"$1\" = --version ] && echo 'cloudflared version 2026.12.2 (synthetic)' && exit";
        self.fake(name, &format!("{version}\n{setup}"))
    }
}

impl Drop for Stage {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

pub struct Fake {
    pub path: String,
    calls: UnixListener,
}

impl Fake {
    /// 等到它又被启动一次。
    pub async fn started(&self) -> Puppet {
        let (read, write) = soon(self.calls.accept()).await.unwrap().0.into_split();
        let mut puppet =
            Puppet { lines: BufReader::new(read).lines(), write, heard: VecDeque::new(), hello: Value::Null };
        puppet.hello = puppet.receive().await.expect("木偶没有报到");
        puppet
    }

    /// 没有新的启动在等待。启动者须已经确定不会再启动它。
    pub fn is_idle(&self) -> bool {
        let mut context = std::task::Context::from_waker(std::task::Waker::noop());
        self.calls.poll_accept(&mut context).is_pending()
    }

    pub fn program(&self) -> Program {
        Program { path: self.path.clone().into(), args: Vec::new() }
    }
}

/// 一个正在运行的假组件。丢弃它就是让组件立即退出。
pub struct Puppet {
    hello: Value,
    lines: Lines<BufReader<OwnedReadHalf>>,
    write: OwnedWriteHalf,
    /// 等待应答时读到的标准输入。
    heard: VecDeque<Option<String>>,
}

impl Puppet {
    pub fn pid(&self) -> i32 {
        self.hello["pid"].as_i64().unwrap() as i32
    }

    pub fn parent(&self) -> i32 {
        self.hello["parent"].as_i64().unwrap() as i32
    }

    pub fn args(&self) -> Vec<&str> {
        self.hello["args"].as_array().unwrap().iter().map(|arg| arg.as_str().unwrap()).collect()
    }

    /// 组件得到的环境，不含 sh 自己添加的变量。
    pub fn env(&self) -> BTreeMap<String, String> {
        let mut env: BTreeMap<String, String> = serde_json::from_value(self.hello["env"].clone()).unwrap();
        env.retain(|name, _| !["PWD", "OLDPWD", "SHLVL", "_"].contains(&name.as_str()));
        env
    }

    async fn receive(&mut self) -> Option<Value> {
        let line = soon(self.lines.next_line()).await.ok().flatten()?;
        Some(serde_json::from_str(&line).unwrap())
    }

    /// 执行一条指令并返回结果。`None` 表示组件已经退出。
    async fn act(&mut self, name: &str, value: impl Into<Value>) -> Option<Value> {
        let command = json!({"act": name, "value": value.into()});
        self.write.write_all(format!("{command}\n").as_bytes()).await.ok()?;
        loop {
            let mut message = self.receive().await?;
            if let Some(line) = message.get("heard") {
                self.heard.push_back(line.as_str().map(str::to_owned));
            } else {
                return Some(message["done"].take());
            }
        }
    }

    /// 向标准输出写一行；假守卫则写入通道。
    pub async fn print(&mut self, line: impl ToString) {
        self.act("print", line.to_string()).await.expect("组件已经退出");
    }

    /// 向标准错误写一行。守卫可能因此立即结束组件。
    pub async fn warn(&mut self, line: &str) {
        self.act("warn", line).await;
    }

    /// 在 127.0.0.1 上监听，返回端口。接入的连接原样回显。
    pub async fn listen(&mut self) -> u16 {
        self.act("listen", ()).await.expect("组件已经退出").as_u64().unwrap() as u16
    }

    /// 监听至今接入的连接数。
    pub async fn connections(&mut self) -> u64 {
        self.act("connections", ()).await.expect("组件已经退出").as_u64().unwrap()
    }

    /// 之后的连接先向标准错误写出这段文字再断开；`None` 恢复回显。
    pub async fn refuse(&mut self, text: Option<&str>) {
        self.act("refuse", text).await.expect("组件已经退出");
    }

    /// 从此不停地向标准错误写无关的日志。
    pub async fn babble(&mut self) {
        self.act("babble", ()).await.expect("组件已经退出");
    }

    /// 确认仍在运行。第一次往返期间到期的强制结束，会使第二次往返失败。
    pub async fn assert_running(&mut self) {
        for _ in 0..2 {
            self.act("ping", ()).await.expect("组件已经退出");
        }
    }

    /// 没有等待处理的标准输入。
    pub async fn is_quiet(&mut self) -> bool {
        self.assert_running().await;
        self.heard.is_empty()
    }

    /// 组件读到的下一行标准输入，`None` 表示标准输入已经关闭。
    pub async fn heard(&mut self) -> Option<String> {
        while self.heard.is_empty() {
            let message = self.receive().await.expect("组件已经退出");
            self.heard.push_back(message["heard"].as_str().map(str::to_owned));
        }
        self.heard.pop_front().unwrap()
    }

    /// 让组件以指定状态退出，并等到它结束。
    pub async fn exit(mut self, code: i32) {
        assert!(self.act("exit", code).await.is_none());
    }

    /// 等到进程结束。
    pub async fn ended(mut self) {
        while self.receive().await.is_some() {}
    }
}

/// 木偶角色的入口。
pub fn puppet(mut args: impl Iterator<Item = String>) -> ! {
    let stage = StdUnixStream::connect(args.next().unwrap()).unwrap();
    // 通道就是标准输入时，本进程扮演守卫。
    let mut out: Box<dyn Write> = if env::var_os(ipc::ENV).is_some() {
        Box::new(StdUnixStream::from(io::stdin().as_fd().try_clone_to_owned().unwrap()))
    } else {
        // 测试框架可能已经写了半行。
        println!();
        Box::new(io::stdout())
    };
    let say = |mut stage: &StdUnixStream, message: Value| {
        // 舞台已经关闭时由下面的读取发现。
        let _ = stage.write_all(format!("{message}\n").as_bytes());
    };
    let env: BTreeMap<String, String> = env::vars().collect();
    let args: Vec<String> = args.collect();
    let parent = std::os::unix::process::parent_id();
    say(&stage, json!({"pid": std::process::id(), "parent": parent, "args": args, "env": env}));
    let ears = stage.try_clone().unwrap();
    thread::spawn(move || {
        for line in io::stdin().lines().map_while(Result::ok) {
            say(&ears, json!({"heard": line}));
        }
        say(&ears, json!({"heard": null}));
    });
    let refusal: Arc<Mutex<Option<String>>> = Arc::default();
    let connections: Arc<AtomicU32> = Arc::default();
    for line in io::BufReader::new(&stage).lines().map_while(Result::ok) {
        let command: Value = serde_json::from_str(&line).unwrap();
        let value = &command["value"];
        let mut done = Value::Null;
        match command["act"].as_str().unwrap() {
            "print" => {
                writeln!(out, "{}", value.as_str().unwrap()).unwrap();
                out.flush().unwrap();
            }
            "warn" => eprintln!("{}", value.as_str().unwrap()),
            "listen" => {
                let listener = StdTcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
                done = listener.local_addr().unwrap().port().into();
                let (refusal, connections) = (refusal.clone(), connections.clone());
                thread::spawn(move || {
                    for stream in listener.incoming() {
                        connections.fetch_add(1, Ordering::SeqCst);
                        let (stream, refusal) = (stream.unwrap(), refusal.clone());
                        thread::spawn(move || answer(stream, refusal.lock().unwrap().clone()));
                    }
                });
            }
            "connections" => done = connections.load(Ordering::SeqCst).into(),
            "refuse" => *refusal.lock().unwrap() = value.as_str().map(str::to_owned),
            "babble" => drop(thread::spawn(|| {
                loop {
                    eprintln!("INF Forwarding https://access.example.test/private-onetime-link");
                }
            })),
            "ping" => {}
            "exit" => exit(value.as_i64().unwrap() as i32),
            act => panic!("未知指令 {act}"),
        }
        say(&stage, json!({"done": done}));
    }
    exit(0)
}

fn answer(mut stream: std::net::TcpStream, refusal: Option<String>) {
    let mut input = Vec::new();
    let _ = stream.read_to_end(&mut input);
    match refusal {
        Some(text) => eprintln!("{text}"),
        None => drop(stream.write_all(&input)),
    }
}

/// 向线路的本地端点发送一段文字，返回收到的全部内容。
pub async fn exchange(status: &RouteStatus, text: &str) -> io::Result<String> {
    let address = (status.dial_host.as_deref().unwrap(), status.dial_port.unwrap());
    let mut stream = TcpStream::connect(address).await?;
    stream.write_all(text.as_bytes()).await?;
    stream.shutdown().await?;
    let mut reply = String::new();
    soon(stream.read_to_string(&mut reply)).await?;
    Ok(reply)
}

pub fn is_alive(pid: i32) -> bool {
    test_kill_process(Pid::from_raw(pid).unwrap()) != Err(Errno::SRCH)
}

pub fn signal(pid: i32, signal: Signal) {
    kill_process(Pid::from_raw(pid).unwrap(), signal).unwrap();
}

pub fn kill(pid: i32) {
    signal(pid, Signal::KILL);
}

/// 被冻结的进程。丢弃时恢复运行，用例失败时它才能看到通道关闭并退出。
pub struct Asleep(Pid);

impl Drop for Asleep {
    fn drop(&mut self) {
        let _ = kill_process(self.0, Signal::CONT);
    }
}

/// 冻结本进程启动的一个守卫，等到它真正停下：信号送达之后它还可能再运行一会儿。
pub fn freeze(pid: i32) -> Asleep {
    signal(pid, Signal::STOP);
    let asleep = Asleep(Pid::from_raw(pid).unwrap());
    waitid(WaitId::Pid(asleep.0), WaitIdOptions::STOPPED | WaitIdOptions::NOWAIT).unwrap();
    asleep
}

/// 让其他任务处理完已经发生的事。
pub async fn settle() {
    for _ in 0..10 {
        tokio::task::yield_now().await;
    }
}

/// UU 组件的一条状态事件，未写明的字段取正常值。
pub fn state(port: u16, asked: u64, changes: Value) -> Value {
    let mut state = json!({
        "role": "client", "version": "test", "control": 1, "listen": format!("127.0.0.1:{port}"),
        "device": "device-private-id", "target": "127.0.0.1:57723", "identity": "authorized",
        "session": "connected", "generation": 1, "route": "p2p", "target_state": "accepted",
        "device_online": true, "error": null, "retry_at": null,
        "streams": {"active": 0, "connecting": 0, "draining": 0},
    });
    state.as_object_mut().unwrap().extend(changes.as_object().unwrap().clone());
    json!({"event": "state", "asked": asked, "state": state})
}

fn line(id: &str, carrier: Carrier) -> Line {
    Line { id: id.to_owned(), endpoint_id: "exit".to_owned(), carrier }
}

pub fn tcp_route(id: &str, port: u16) -> Line {
    line(id, Carrier::Tcp { host: "127.0.0.1".to_owned(), port })
}

pub fn uu_route(id: &str, helper: &str, state_dir: &str) -> Line {
    let config = uu::Config {
        helper: helper.to_owned(),
        state_dir: state_dir.to_owned(),
        device_id: "device-private-id".to_owned(),
        target: "127.0.0.1:57723".to_owned(),
        listen_port: 57_724,
    };
    line(id, Carrier::Uu(config))
}

pub fn cloudflare_route(id: &str, helper: &str, state_dir: &str) -> Line {
    let hostname = format!("{id}.example.test");
    let access = cloudflare::Access { hostname, helper: helper.to_owned(), state_dir: state_dir.to_owned() };
    line(id, Carrier::Cloudflare(access))
}

pub fn connector(helper: &str, state_dir: &str, token_file: &str) -> Line {
    let (helper, state_dir) = (helper.to_owned(), state_dir.to_owned());
    let config = cloudflare::Connector { helper, state_dir, token_file: token_file.to_owned() };
    line("connector", Carrier::Connector(config))
}

/// 运行中的线路池和它的全部通知。
pub struct Run {
    pub pool: Pool,
    history: watch::Receiver<Vec<Vec<RouteStatus>>>,
}

impl Run {
    pub fn new(routes: Vec<Line>, guard: Program) -> Self {
        Self::with(routes, guard, |pool| pool)
    }

    /// 退避缩短到不必等待。
    pub fn eager(routes: Vec<Line>, guard: Program) -> Self {
        Self::with(routes, guard, |pool| pool.with_delays(Duration::ZERO, Duration::from_secs(1)))
    }

    pub fn with(routes: Vec<Line>, guard: Program, adjust: impl FnOnce(Pool) -> Pool) -> Self {
        let (record, history) = watch::channel(Vec::new());
        let pool = Pool::new(guard, move |states| record.send_modify(|history| history.push(states)));
        let pool = adjust(pool);
        pool.prepare(routes, true).unwrap();
        Self { pool, history }
    }

    /// 等到快照满足条件。
    pub async fn until(&mut self, check: impl Fn(&[RouteStatus]) -> bool) -> Vec<RouteStatus> {
        loop {
            self.history.borrow_and_update();
            let states = self.pool.snapshot();
            if check(&states) {
                return states;
            }
            soon(self.history.changed()).await.unwrap();
        }
    }

    pub fn history(&self) -> Vec<Vec<RouteStatus>> {
        self.history.borrow().clone()
    }
}

/// 在另一个进程里运行线路池，返回进程和它逐行输出的快照。
pub fn own(routes: &[Line]) -> (Child, Lines<BufReader<tokio::process::ChildStdout>>) {
    let mut command = tokio::process::Command::new(env::current_exe().unwrap());
    command.args(["role", "--exact", "--nocapture", "--", "owner"]);
    for Line { id, carrier, .. } in routes {
        match carrier {
            Carrier::Uu(config) => command.args(["uu", id, &config.helper, &config.state_dir]),
            Carrier::Cloudflare(access) => command.args(["cloudflare", id, &access.helper, &access.state_dir]),
            Carrier::Tcp { .. } | Carrier::Connector(_) => panic!("没有用到"),
        };
    }
    let mut child = command.stdin(Stdio::null()).stdout(Stdio::piped()).kill_on_drop(true).spawn().unwrap();
    let output = child.stdout.take().unwrap();
    (child, BufReader::new(output).lines())
}

/// 监管者角色的入口。
pub fn owner(args: impl Iterator<Item = String>) -> ! {
    wataru_process::log::install();
    let args: Vec<_> = args.collect();
    let routes = args.chunks(4).map(|route| match route {
        [kind, id, helper, state_dir] if kind == "uu" => uu_route(id, helper, state_dir),
        [_, id, helper, state_dir] => cloudflare_route(id, helper, state_dir),
        _ => panic!("参数不完整"),
    });
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    runtime.block_on(async {
        let pool = Pool::new(guard(), |states| println!("\n{}", json!(states)));
        pool.prepare(routes.collect(), true).unwrap();
        std::future::pending().await
    })
}

/// 暂停的时钟。存活期间时间只由 `advance` 推动，等待真实子进程不会触发期限；操作因此只能靠事件完成，
/// 与机器快慢无关。
pub struct Frozen {
    /// 丢弃时放行。
    _release: mpsc::Sender<()>,
    overdue: Arc<AtomicBool>,
}

impl Frozen {
    pub fn new() -> Self {
        let (release, held) = mpsc::channel::<()>();
        let overdue = Arc::<AtomicBool>::default();
        let expired = overdue.clone();
        // 有阻塞任务在运行时，tokio 不会自动快进。用例出错时最多停留一分钟，之后由各处的超时报告。
        tokio::task::spawn_blocking(move || {
            let result = held.recv_timeout(Duration::from_secs(60));
            expired.store(result == Err(mpsc::RecvTimeoutError::Timeout), Ordering::SeqCst);
        });
        tokio::time::pause();
        Self { _release: release, overdue }
    }

    /// 时钟恢复正常走动。
    pub fn thaw(self) {
        tokio::time::resume();
    }
}

impl Drop for Frozen {
    fn drop(&mut self) {
        // 停留过久之后时钟自行快进，没有发生的事由期限代替，用例仍可能走到结尾。
        assert!(thread::panicking() || !self.overdue.load(Ordering::SeqCst), "时钟冻结期间有事件一直没有发生");
    }
}
