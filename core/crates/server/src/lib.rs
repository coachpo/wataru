//! 出口：认证后转发 TCP、UDP 与 IP 包。

mod config;
mod failures;
mod session;
mod tun;

pub use config::{Config, HELP};
pub use session::Server;

use std::sync::Arc;
use wataru_base::{
    addr::is_loopback_host,
    config::{Common, Env},
    ipc::inherited,
    listener::address_text,
    log::{exit, fail, guard_panics, log},
    service::{Signals, Slots, listen, serve, startup},
    sock::raise_file_limit,
};

/// Linux 软件包中的独立出口命令。
pub fn main(args: impl IntoIterator<Item = String>) -> ! {
    run_cli("wataru-server", args)
}

/// 内核的出口角色。
pub fn role(args: impl IntoIterator<Item = String>) -> ! {
    run_cli("wataru-core server", args)
}

fn run_cli(command: &str, args: impl IntoIterator<Item = String>) -> ! {
    let config = match Config::load(args, &Env::process()) {
        Ok(Some(config)) => config,
        Ok(None) => {
            print!("用法: {command} [选项]\n\n{HELP}");
            exit(0);
        }
        Err(fault) => fail(fault),
    };
    guard_panics();
    raise_file_limit();
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build();
    runtime.unwrap_or_else(|error| fail(error)).block_on(run(config))
}

async fn run(config: Config) -> ! {
    let supervised = std::env::var_os("WATARU_SUPERVISED").is_some_and(|value| value == "1");
    let (sender, mut receiver) = inherited().and_then(Result::ok).unzip();
    let binding = listen(&config.common.host, config.common.port);
    let Some(result) = startup(supervised, receiver.as_mut(), binding).await else { exit(0) };
    let listening = result.unwrap_or_else(|fault| fail(fault));
    let signals = Signals::watch();
    describe(&config, listening.address.port());
    if let Some(sender) = &sender {
        sender.send(&listening.announcement(&config.common.host));
    }
    let parent = receiver
        .as_mut()
        .filter(|_| supervised)
        .map(|receiver| async { while receiver.recv::<serde_json::Value>().await.is_some() {} });
    let slots = Slots::new(config.common.max_connections);
    let server = Arc::new(Server::new(config));
    let accept = |stream, peer: std::net::SocketAddr, slot| {
        let server = server.clone();
        tokio::spawn(async move {
            server.serve(stream, &format!("{}:{}", address_text(&peer), peer.port())).await;
            drop(slot);
        });
    };
    let reason = tokio::select! {
        never = serve(&listening, &slots, |_| {}, accept) => match never {},
        reason = signals.stop_requested(parent) => reason,
    };
    log(format_args!("收到 {reason}，正在关闭…"));
    exit(0)
}

fn describe(config: &Config, port: u16) {
    let Config { common, allow_target, udp, tun_helper, mtu, .. } = config;
    let Common { host, connect, heartbeat, stall, max_connections, .. } = common;
    let limit = if *max_connections == 0 { "不限".to_owned() } else { max_connections.to_string() };
    log(format_args!("隧道服务器已监听 {host}:{port}（连接上限 {limit}）"));
    if let Some(target) = allow_target {
        log(format_args!("仅允许目标 {target}"));
    }
    let [connect, heartbeat, stall] = [connect, heartbeat, stall].map(|limit| limit.as_millis());
    log(format_args!("传输: TLS 1.3 / wataru/tcp-1；目标拨号 {connect}ms，存活 {heartbeat}ms，无进展 {stall}ms"));
    let udp = if *udp { "开启" } else { "关闭" };
    let ip = tun_helper.as_ref().map_or_else(|| "关闭".to_owned(), |_| format!("MTU 上限 {mtu}"));
    log(format_args!("wataru/packet-1：UDP {udp}，IP {ip}"));
    if !is_loopback_host(host) {
        log("注意: TLS 入口监听非回环地址，请核对可访问该端口的网络范围。");
    }
}
