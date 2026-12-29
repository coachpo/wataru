//! 入口和其他对端的替身。它们由测试程序重新执行自己得到，行为由参数决定。

use crate::kernel;
use serde_json::{Map, Value, json};
use std::{env, fs::OpenOptions, io::Write, path::Path, pin::pin, process::exit, sync::mpsc, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    select,
    signal::unix::{SignalKind, signal},
};
use wataru_base::{Abort, instance, ipc, log, service};
use wataru_supervisor::{Command, Launch, command, launch};

/// 替身无人理会时最多停留这么久，用例中途失败也不会留下进程。
const PATIENCE: Duration = Duration::from_secs(30);

/// 没有人读取标准输出时连续写日志。恢复读取后报告跳过的条数，再写最后一行。
pub fn flood_log(args: &[String]) -> ! {
    let [lines, width] = [0, 1].map(|index| args[index].parse::<usize>().unwrap());
    let (skipped, gap) = mpsc::channel();
    log::on_skipped(move |count| skipped.send(count).unwrap());
    let line = "a".repeat(width);
    (0..lines).for_each(|_| log::log(&line));
    eprintln!("写完");
    eprintln!("{}", gap.recv_timeout(PATIENCE).expect("没有报告跳过的条数"));
    log::log("恢复之后");
    log::exit(0)
}

fn block_on(work: impl Future<Output = ()>) -> ! {
    tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(work);
    exit(0);
}

fn option<'a>(args: &'a [String], name: &str) -> Option<&'a str> {
    args.iter().position(|arg| arg == name).map(|index| args[index + 1].as_str())
}

/// 测试直接给出的消息，请求的标识由替身补上。
fn replies(messages: &Value, id: &Value) -> Vec<Value> {
    let mut messages = messages.as_array().cloned().unwrap_or_default();
    messages.iter_mut().filter(|message| message["type"] != "event").for_each(|message| message["id"] = id.clone());
    messages
}

/// 入口替身：像真实入口一样监听并应答监管者，把收到的一切记入 `--trace` 指定的文件。
///
/// `--behave` 是一个 JSON 对象：
/// - `fail`：不监听，报告这个启动错误后退出；
/// - `mute`：一直不报告监听；
/// - `exitOnSample`：收到首个采样请求时发出 `lastWords` 中的消息，再以这个退出码退出；
/// - `sampleGate`：等待指定文件出现后才应答采样；
/// - `samples`：最多应答这么多次采样；
/// - `stubborn`：忽略停止信号。
pub fn worker(args: &[String]) -> ! {
    let behave: Value = option(args, "--behave").map_or(json!({}), |text| serde_json::from_str(text).unwrap());
    let trace = option(args, "--trace").expect("测试总是记录入口").to_owned();
    let (host, port) = (option(args, "--host").unwrap_or("127.0.0.1"), option(args, "--port").unwrap_or("0"));
    let record = |entry: Value| {
        let mut file = OpenOptions::new().append(true).create(true).open(&trace).unwrap();
        file.write_all(format!("{entry}\n").as_bytes()).unwrap();
    };
    block_on(async {
        let (channel, mut messages) = ipc::inherited().expect("入口由监管者派生").unwrap();
        let mut interrupt = signal(SignalKind::interrupt()).unwrap();
        let mut terminate = signal(SignalKind::terminate()).unwrap();
        let variable = |name| env::var(name).ok();
        record(json!({"started": {
            "pid": std::process::id(), "supervisor": std::os::unix::process::parent_id(), "args": args,
            "directory": env::current_dir().unwrap(), "supervised": variable("WATARU_SUPERVISED"),
            "desktop": variable("WATARU_DESKTOP"), "network": variable("WATARU_NETWORK"),
        }}));
        if variable("WATARU_NETWORK").is_some() {
            let Some(message) = messages.recv::<Value>().await else { return };
            assert_eq!(message["type"], "network", "运行配置必须是第一条消息");
            let identity = &message["bridgeIdentity"];
            if !identity.is_null() {
                let port = message["bridgePort"].as_u64().unwrap_or(40_000 + u64::from(std::process::id()) % 10_000);
                channel.send(&json!({"type": "bridge", "bridge": {
                    "bridgePort": port, "token": identity["token"], "certificate": identity["certificate"],
                }}));
            }
            record(json!({"received": message}));
        }
        let failure = match behave["fail"].as_str() {
            Some(code) => Some(code.to_owned()),
            None if behave["mute"] == true => None,
            None => match service::listen(host, port.parse().unwrap()).await {
                Ok(listening) => {
                    channel.send(&listening.announcement(host));
                    log::log(format_args!("已监听 {}", listening.address));
                    std::mem::forget(listening);
                    None
                }
                Err(fault) => Some(fault.code().to_owned()),
            },
        };
        if let Some(code) = failure {
            channel.send(&json!({"type": "startupError", "code": code}));
            channel.flushed().await;
            log::fail(code);
        }
        let mut samples = 0u64;
        let mut later = Vec::new();
        loop {
            let stop = select! {
                message = messages.recv::<Value>() => Ok(message),
                _ = interrupt.recv() => Err("SIGINT"),
                _ = terminate.recv() => Err("SIGTERM"),
            };
            let message = match stop {
                Ok(message) => message,
                Err(_) if behave["stubborn"] == true => continue,
                Err(signal) => {
                    log::log(format_args!("入口收到 {signal}"));
                    log::exit(0);
                }
            };
            // 监管者结束，入口随之退出。
            let Some(message) = message else { log::exit(0) };
            record(json!({"received": message}));
            let id = &message["id"];
            match message["type"].as_str().unwrap() {
                "sample" => {
                    if let Some(gate) = behave["sampleGate"].as_str() {
                        crate::support::eventually("允许采样", async || Path::new(gate).exists().then_some(())).await;
                    }
                    if let Some(code) = behave["exitOnSample"].as_i64() {
                        replies(&behave["lastWords"], id).iter().for_each(|reply| _ = channel.send(reply));
                        channel.flushed().await;
                        exit(code as i32);
                    }
                    samples += 1;
                    if behave["samples"].as_u64().is_none_or(|limit| samples <= limit) {
                        channel
                            .send(&json!({"type": "metrics", "id": id, "metrics": {"seq": samples, "activeCount": 0}}));
                    }
                }
                "probe" => {
                    replies(&message["probe"]["replies"], id).iter().for_each(|reply| _ = channel.send(reply));
                    later = replies(&message["probe"]["later"], id);
                }
                "networkChanged" | "clearLearning" | "reloadRules" => {
                    // `later` 留到下一个动作才发，供测试在两批消息之间改变线路状态。
                    later.drain(..).for_each(|reply| _ = channel.send(&reply));
                    channel.send(&json!({"type": "updated", "id": id, "data": {}}));
                }
                _ => {}
            }
        }
    })
}

/// UU 组件替身：机器接口与 `uu-client run` 相同，不连接任何服务。行为由状态目录中的 `script.json` 决定，
/// 其中 `stubborn` 忽略停止要求，`silent` 不应答对状态的索取。
pub fn uu_helper(args: &[String]) -> ! {
    assert_eq!((args[0].as_str(), args[1].as_str(), args[3].as_str()), ("--json", "--state-dir", "run"));
    let directory = Path::new(&args[2]).to_owned();
    let script = || {
        let text = std::fs::read_to_string(directory.join("script.json")).unwrap();
        let mut state = json!({
            "identity": "authorized", "session": "connected", "route": "p2p", "target_state": "accepted",
            "device_online": true, "error": null, "retry_at": null, "version": "test", "outside": [],
            "streams": {"active": 0, "connecting": 0, "draining": 0},
        });
        state.as_object_mut().unwrap().extend(serde_json::from_str::<Map<String, Value>>(&text).unwrap());
        state
    };
    let mut runs = OpenOptions::new().append(true).create(true).open(directory.join("runs")).unwrap();
    runs.write_all(format!("{}\n", std::process::id()).as_bytes()).unwrap();
    block_on(async {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let listen = listener.local_addr().unwrap().to_string();
        let mut terminate = signal(SignalKind::terminate()).unwrap();
        let mut input = BufReader::new(tokio::io::stdin()).lines();
        let mut poll = tokio::time::interval(Duration::from_millis(10));
        let (mut state, mut generation, mut asked) = (script(), 0, 0);
        let mut connected = false;
        loop {
            generation += u64::from(!connected && state["session"] == "connected");
            connected = state["session"] == "connected";
            (state["listen"], state["generation"]) = (listen.clone().into(), generation.into());
            println!("{}", json!({"event": "state", "asked": asked, "state": state}));
            let (stubborn, silent) = (state["stubborn"] == true, state["silent"] == true);
            loop {
                select! {
                    line = input.next_line() => match line {
                        Ok(Some(_)) if silent => {}
                        Ok(Some(_)) => { asked += 1; break }
                        _ if stubborn => tokio::time::sleep(PATIENCE).await,
                        _ => exit(0),
                    },
                    _ = terminate.recv(), if !stubborn => exit(0),
                    _ = poll.tick() => {
                        let mut next = script();
                        (next["listen"], next["generation"]) = (state["listen"].clone(), state["generation"].clone());
                        if next != state {
                            state = next;
                            break;
                        }
                    }
                }
            }
        }
    })
}

/// 占住一条失效记录的清理锁，直到被终止。
pub fn hold_cleanup(args: &[String]) -> ! {
    block_on(async {
        let query = || async {
            println!("paused");
            tokio::time::sleep(PATIENCE).await;
            exit(1)
        };
        instance::clear_stale(Path::new(&args[0]), args[1].parse().unwrap(), query).await.unwrap();
    })
}

/// 启动一个桌面实例，查询一次，打印快照后退出，相当于用户关闭控制台。
pub fn console(args: &[String]) -> ! {
    block_on(async {
        let directory = env::current_dir().unwrap();
        let start = Launch {
            state_dir: args[0].clone().into(),
            request_id: "console".into(),
            route_id: "route-1".into(),
            config_revision: "v1".into(),
            args: serde_json::from_str(&args[1]).unwrap(),
            network: None,
        };
        let (kernel, signal) = (kernel(), Abort::new());
        let live = launch(&kernel, start, &signal).await.unwrap();
        let snapshot = Command {
            state_dir: args[0].clone().into(),
            action: "snapshot".into(),
            expected: None,
            probe: None,
            cursor: Some(live["cursor"].clone()),
            network_id: None,
        };
        // 连接较深的状态目录要临时切换工作目录，等待应答时必须已经恢复。
        let mut query = pin!(command(&kernel, snapshot, &signal, |_| {}));
        select! {
            biased;
            _ = &mut query => panic!("应答不可能立即到达"),
            () = std::future::ready(()) => {}
        }
        assert_eq!(env::current_dir().unwrap(), directory);
        assert_eq!(query.await.unwrap()["runID"], live["runID"]);
        println!("{live}");
    })
}
