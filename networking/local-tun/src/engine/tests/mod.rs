//! 引擎各部分的用例。

mod dns;
mod groups;
mod handle;
mod owner;
mod policy;
mod recommended;
mod resolver;
mod subscriptions;

use super::{
    Decide, Family, Owner, Refusal,
    config::Config,
    decider::{Action, Connection, Decider, Host},
};
use futures::{FutureExt, future::LocalBoxFuture};
use serde_json::{Value, json};
use std::{
    cell::RefCell,
    fs::{self, Permissions},
    net::{IpAddr, SocketAddr},
    os::unix::fs::PermissionsExt,
    path::PathBuf,
    process::{Command, Stdio},
    rc::Rc,
    sync::atomic::{AtomicUsize, Ordering},
};
use tokio::task::yield_now;
use wataru_dns::{Transport, wire};
use wataru_policy::address::format_ip;

/// 离开作用域时连同内容删除的目录。
struct Folder(PathBuf);

impl Folder {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let name = format!("wataru-engine-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed));
        let path = std::env::temp_dir().join(name);
        fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn file(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }

    /// 与控制台一样，写完整个文件再改名替换。
    fn publish(&self, name: &str, content: impl AsRef<[u8]>) {
        let staged = self.file("staged");
        fs::write(&staged, content).unwrap();
        fs::rename(staged, self.file(name)).unwrap();
    }

    /// 归属查询助手的替身：逐行读入查询，由 `body` 决定怎样应答。查询在变量 `q` 里，`$0` 是助手自己的路径。
    fn helper(&self, body: &str) -> PathBuf {
        let path = self.file("helper");
        fs::write(&path, format!("#!/bin/sh\nwhile IFS= read -r q; do\n{body}\ndone\n")).unwrap();
        fs::set_permissions(&path, Permissions::from_mode(0o700)).unwrap();
        // 并行的用例派生进程时可能暂时带走刚才的写描述符，系统此时拒绝执行这个文件。
        let start = || Command::new(&path).stdin(Stdio::null()).status();
        while start().is_err_and(|error| error.kind() == std::io::ErrorKind::ExecutableFileBusy) {}
        path
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// 一次接管的引擎。事件按产生的次序记录。
struct Lab {
    decider: Decider,
    events: Rc<RefCell<Vec<Value>>>,
}

/// 各用例共用的配置：入口 `a`、`b`，接管一个域名后缀和两段文档地址。
fn plan(changes: Value) -> Value {
    let mut config = json!({
        "entries": [{ "id": "a", "port": 12001 }, { "id": "b", "port": 12002 }],
        "defaultEntry": "a",
        "fakeIP": true, "domains": ["app.test"], "networks": ["192.0.2.0/24", "2001:db8::/32"],
        "exclude": ["203.0.113.1"], "physical4": 2, "physical6": 3, "physicalDNS": ["203.0.113.53"],
    });
    for (field, value) in changes.as_object().unwrap() {
        config[field] = value.clone();
    }
    config
}

/// 一条本地规则。`target` 是入口、策略组、`direct` 或 `reject`，标识与类型相同。
fn rule(kind: &str, value: &str, target: &str) -> Value {
    match target {
        "direct" | "reject" => json!({ "id": kind, "type": kind, "value": value, "action": target }),
        _ => json!({ "id": kind, "type": kind, "value": value, "action": "proxy", "endpointID": target }),
    }
}

impl Lab {
    fn try_new(config: Value, change: impl FnOnce(&mut Host)) -> Decide<Self> {
        let config: Config = serde_json::from_value(config).map_err(|_| Refusal("invalid"))?;
        let mut host = Host::system(&config);
        change(&mut host);
        let events: Rc<RefCell<Vec<Value>>> = Rc::default();
        let log = events.clone();
        let decider = Decider::new(&config, host, Rc::new(move |event| log.borrow_mut().push(event)))?;
        Ok(Self { decider, events })
    }

    fn with(config: Value, change: impl FnOnce(&mut Host)) -> Self {
        Self::try_new(config, change).unwrap()
    }

    fn new(config: Value) -> Self {
        Self::with(config, |_| {})
    }

    /// 判定从 `192.0.2.1:52000` 发往 `address` 的一条新连接。
    async fn open_port(&self, id: u64, address: &str, port: u16) -> Action {
        let source = SocketAddr::from(([192, 0, 2, 1], 52000));
        let target = SocketAddr::new(address.parse().unwrap(), port);
        self.decider.tcp(Connection { id, source, target }, &|| true).await
    }

    async fn open(&self, id: u64, address: &str) -> Action {
        self.open_port(id, address, 443).await
    }

    /// 向虚拟解析器查询，得到完整的应答报文。报文必须合法，并且与问题相符。
    async fn exchange(&self, host: &str, kind: u16, id: u64) -> Option<Vec<u8>> {
        let question = query(host, kind, id as u16);
        let reply = self.decider.dns(id, &question, &|| true).await?;
        let parsed = wire::parse_query(&question).unwrap();
        let checked = wire::inspect_response(reply.clone().into(), &parsed, Transport::Udp).unwrap();
        assert_eq!(checked.packet, reply);
        Some(reply)
    }

    /// 虚拟解析器给出的地址。没有记录时为 `NODATA`，拒绝应答时没有结果。
    async fn resolve(&self, host: &str, kind: u16) -> Option<String> {
        self.exchange(host, kind, 1).await.map(|reply| address(&reply).unwrap_or("NODATA".to_owned()))
    }

    fn events(&self) -> Vec<Value> {
        self.events.borrow().clone()
    }

    fn last(&self) -> Value {
        self.events.borrow().last().unwrap().clone()
    }

    fn events_named(&self, name: &str) -> Vec<Value> {
        self.events().into_iter().filter(|event| event["event"] == name).collect()
    }
}

fn proxied(port: u16, target: &str) -> Action {
    Action::Proxy { port, target: target.to_owned(), alternatives: Vec::new() }
}

/// 首选入口的端口，没有交给代理时没有结果。
fn port(action: &Action) -> Option<u16> {
    if let Action::Proxy { port, .. } = action { Some(*port) } else { None }
}

/// 让其他本地任务执行到各自的等待为止。
async fn settle() {
    for _ in 0..32 {
        yield_now().await;
    }
}

/// 归属查询的替身，记录每次查询的请求号。
fn identify(
    host: &mut Host,
    answer: impl Fn(u64) -> LocalBoxFuture<'static, Owner> + 'static,
) -> Rc<RefCell<Vec<u64>>> {
    let calls: Rc<RefCell<Vec<u64>>> = Rc::default();
    let log = calls.clone();
    host.identify = Rc::new(move |connection, _| {
        log.borrow_mut().push(connection.id);
        answer(connection.id)
    });
    calls
}

type Lookups = Rc<RefCell<Vec<(String, Family, Vec<IpAddr>)>>>;

/// 直连解析的替身，记录每次查询的域名、地址族和服务器。
fn resolving(host: &mut Host, answer: impl Fn() -> LocalBoxFuture<'static, Option<Vec<IpAddr>>> + 'static) -> Lookups {
    let calls = Lookups::default();
    let log = calls.clone();
    host.resolve = Rc::new(move |name, family, servers| {
        log.borrow_mut().push((name, family, servers.to_vec()));
        answer()
    });
    calls
}

/// 总是得到同一组地址的直连解析。
fn resolved(host: &mut Host, addresses: &[&str]) -> Lookups {
    let addresses: Vec<IpAddr> = addresses.iter().map(|address| address.parse().unwrap()).collect();
    resolving(host, move || std::future::ready(Some(addresses.clone())).boxed_local())
}

const A: u16 = 1;
const AAAA: u16 = 28;

/// 要求递归的 IN 类查询。
fn query(host: &str, kind: u16, id: u16) -> Vec<u8> {
    let mut packet = [id, 0x0100, 1, 0, 0, 0].map(u16::to_be_bytes).concat();
    for label in host.split('.') {
        packet.push(label.len() as u8);
        packet.extend(label.as_bytes());
    }
    packet.push(0);
    packet.extend([kind, 1].map(u16::to_be_bytes).concat());
    packet
}

fn word(packet: &[u8], at: usize) -> u16 {
    u16::from_be_bytes([packet[at], packet[at + 1]])
}

/// 应答里唯一一条记录的地址。
fn address(reply: &[u8]) -> Option<String> {
    let name_end = 12 + reply[12..].iter().position(|byte| *byte == 0).unwrap();
    let address = match (word(reply, 6), word(reply, name_end + 1)) {
        (0, _) => return None,
        (_, A) => IpAddr::from(*reply.last_chunk::<4>().unwrap()),
        _ => IpAddr::from(*reply.last_chunk::<16>().unwrap()),
    };
    Some(format_ip(address))
}

/// 应答码。
fn code(reply: &[u8]) -> u8 {
    reply[3] & 15
}
