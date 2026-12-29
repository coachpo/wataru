//! 入口进程：按命令行或监管者交来的配置运行本地入口。

mod config;
mod desktop;
mod resolvers;

use crate::{
    config::Env,
    shell::{self, Parent, until_stopped},
};
use config::{CommandLine, HELP};
use serde::de::IgnoredAny;
use std::net::SocketAddr;
use wataru_base::{Fault, Result, addr::is_loopback_host, config::Common, log::log};
use wataru_client::{Engine, Listening, Standalone};
use wataru_config::Configuration;
use wataru_process::{Signals, ipc::Receiver};

/// 角色入口。
pub fn main(args: impl IntoIterator<Item = String>) -> ! {
    shell::run(run(args.into_iter().collect()))
}

async fn run(args: Vec<String>) -> Result<()> {
    match Parent::inherited() {
        Some((parent, receiver)) if parent.desktop => desktop::run(args, parent, receiver).await,
        parent => standalone(args, &Env::process(), parent).await,
    }
}

/// 命令行启动的入口。父进程只关心它是否就绪。
async fn standalone(args: Vec<String>, env: &Env, mut parent: Option<(Parent, Receiver)>) -> Result<()> {
    let Some(CommandLine { settings, server }) = config::load(args, env)? else {
        print!("{HELP}");
        return Ok(());
    };
    shell::guard();
    let engine = Engine::new(Standalone, settings)?;
    let Some(started) = shell::started(parent.as_mut(), engine.start()).await else { return Ok(()) };
    let Listening { address, .. } = started?;
    let signals = Signals::watch();
    let configuration = engine.configuration();
    describe(&configuration, &address, &format!("加密隧道 {server}"));
    let disconnected = parent.and_then(|(parent, mut receiver)| {
        parent.listening(&configuration.inbound.listen_host, &address);
        // 没有监管者时也要一直读取，对端的写入才不会失败。
        let drained = tokio::spawn(async move { while receiver.recv::<IgnoredAny>().await.is_some() {} });
        parent.supervised.then_some(async move { drop((drained.await, parent)) })
    });
    until_stopped(signals, disconnected, engine.stop()).await
}

/// 记录监听地址和去向。`egress` 是默认业务的去向。
fn describe(configuration: &Configuration, address: &SocketAddr, egress: &str) {
    let inbound = &configuration.inbound;
    let Common { host, connect, heartbeat, stall, max_connections, .. } = inbound.common();
    let mode = if inbound.fixed_target.is_some() { "固定 TCP 映射" } else { "本地代理（SOCKS5/HTTP）" };
    let target = inbound.fixed_target.as_ref().map(|target| format!(" → {target}")).unwrap_or_default();
    let limit = if max_connections == 0 { "不限".to_owned() } else { max_connections.to_string() };
    log(format_args!("{mode}已监听 {host}:{} → {egress}{target}（连接上限 {limit}）", address.port()));
    let [connect, heartbeat, stall] = [connect, heartbeat, stall].map(|limit| limit.as_millis());
    log(format_args!("传输: TLS 1.3 / wataru/tcp-1；建链 {connect}ms，存活 {heartbeat}ms，无进展 {stall}ms"));
    if !is_loopback_host(&host) {
        log(format_args!("注意: {mode}监听非回环地址，且未启用认证，请确认可信网络。"));
    }
}

/// 运行配置与本程序不匹配，通常是应用已经更新而后台仍是旧版。
fn mismatched() -> Fault {
    Fault::new("ERR_CONFIG_VERSION", "后台实例与内核版本不一致，请停止后重新启动")
}
