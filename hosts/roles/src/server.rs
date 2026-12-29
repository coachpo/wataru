//! 出口进程：命令行、环境变量与父子通道。

use crate::{
    cli::{Options, parse_integer},
    config::{Env, load_common, load_token},
    shell::{self, Parent, until_stopped},
};
use serde::Deserialize;
use serde_json::json;
use std::{sync::Arc, time::Duration};
use wataru_base::{
    Fault, Result,
    addr::{is_loopback_host, parse_fixed_target},
    config::{Common, DEFAULT_MTU, read_file, valid_mtu},
    log::log,
};
use wataru_process::Signals;
use wataru_server::{Config, Engine};
use wataru_tls::ServerTls;

pub const DEFAULT_PORT: u16 = 57723;
const DNS_TTL: u64 = 60;

const FLAGS: &[(&str, &str)] = &[
    ("-p", "port"),
    ("--port", "port"),
    ("-h", "host"),
    ("--host", "host"),
    ("--token-file", "tokenFile"),
    ("--cert-file", "certFile"),
    ("--key-file", "keyFile"),
    ("--allow-target", "allowTarget"),
    ("--udp", "udp"),
    ("--tun-helper", "tunHelper"),
    ("--mtu", "mtu"),
    ("--connect-timeout", "connectTimeoutMs"),
    ("--heartbeat-timeout", "heartbeatTimeoutMs"),
    ("--stall-timeout", "stallTimeoutMs"),
    ("--max-connections", "maxConnections"),
    ("--dns-ttl", "dnsTtl"),
    ("--help", "help"),
];

pub const HELP: &str = "\
Wataru 出口：认证后转发 TCP、可选 UDP 或原始 IP 包。不提供本地 SOCKS5/HTTP 代理。

  -p, --port <端口>             监听端口（默认 57723）
  -h, --host <地址>             监听地址（默认 127.0.0.1）
      --token-file <路径>      32 字节随机客户端凭据的 base64url 文件
      --cert-file <路径>       服务器 PEM 证书链（必填）
      --key-file <路径>        对应 PEM 私钥（必填，权限应为 600）
      --allow-target <主机:端口> 仅允许此 TCP 目标（默认不限）；域名不区分大小写，拒绝时不查 DNS
                               IPv6 写作 [IPv6]:端口，仅支持十六进制分组及 ::
      --udp <0|1>              启用 UDP 数据报转发（默认 0）
      --tun-helper <绝对路径>   指定 Linux wataru-tun，启用 IP 隧道（默认关闭）
      --mtu <字节>             IP 隧道 MTU 上限（1280 至 9000，默认 1280）
                               UDP 和 IP 均不能与 --allow-target 同时启用
      --connect-timeout <毫秒>  连接上游目标的超时（默认 15000）
      --heartbeat-timeout <毫秒> 隧道存活超时（默认 90000）
      --stall-timeout <毫秒>    背压与半关闭无进展超时（默认 300000）
      --max-connections <数量>  并发连接上限（默认 1024，0 表示不限制）
      --dns-ttl <秒>            DNS 缓存有效期（默认 60，0 表示不缓存）
      --help                    显示本帮助

也可用 TUNNEL_TOKEN_FILE / TUNNEL_TOKEN / TUNNEL_TLS_CERT_FILE / TUNNEL_TLS_KEY_FILE，
以及 TUNNEL_PORT / TUNNEL_HOST / TUNNEL_ALLOW_TARGET / TUNNEL_CONNECT_TIMEOUT_MS / TUNNEL_MAX_CONNECTIONS / TUNNEL_DNS_TTL。
存活与无进展期限可用 TUNNEL_HEARTBEAT_TIMEOUT_MS / TUNNEL_STALL_TIMEOUT_MS。
仅接受 TLS 1.3：TCP 用 wataru/tcp-1，能力探测、UDP 与 IP 用 wataru/packet-1。
";

/// 角色入口。`command` 是用户实际输入的命令，写在帮助的开头。
pub fn main(command: &str, args: impl IntoIterator<Item = String>) -> ! {
    shell::run(run(command, args.into_iter().collect()))
}

/// 监管者发来的消息。
#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
enum Message {
    Sample { id: String },
}

async fn run(command: &str, args: Vec<String>) -> Result<()> {
    let mut parent = Parent::inherited();
    let started = match load(args, &Env::process()) {
        Ok(Some(config)) => {
            shell::guard();
            match shell::started(parent.as_mut(), start(config)).await {
                Some(started) => started,
                None => return Ok(()),
            }
        }
        Ok(None) => {
            print!("用法: {command} [选项]\n\n{HELP}");
            return Ok(());
        }
        Err(fault) => Err(fault),
    };
    let (engine, port) = match started {
        Ok(started) => started,
        Err(fault) => {
            if let Some((parent, _)) = parent.filter(|(parent, _)| parent.desktop) {
                parent.startup_failed(&fault).await;
            }
            return Err(fault);
        }
    };
    let signals = Signals::watch();
    describe(engine.config(), port.port());
    let disconnected = parent.and_then(|(parent, mut receiver)| {
        parent.listening(&engine.config().common.host, &port);
        if parent.desktop {
            parent.report_skipped_logs("server");
            tokio::spawn(parent.clone().forward(engine.subscribe(), "server"));
        }
        let (engine, sender) = (engine.clone(), parent.sender.clone());
        let messages = tokio::spawn(async move {
            while let Some(Message::Sample { id }) = receiver.recv().await {
                sender.send(&json!({"type": "metrics", "id": id, "metrics": engine.snapshot()}));
            }
        });
        parent.supervised.then_some(async move { drop((messages.await, parent)) })
    });
    until_stopped(signals, disconnected, engine.stop()).await
}

async fn start(config: Config) -> Result<(Arc<Engine>, std::net::SocketAddr)> {
    let engine = Arc::new(Engine::new(config)?);
    let address = engine.start().await?;
    Ok((engine, address))
}

/// 只要求显示帮助时返回 `None`。
pub fn load(args: impl IntoIterator<Item = String>, env: &Env) -> Result<Option<Config>> {
    let options = Options::parse(args, FLAGS)?;
    if options.has("help") {
        return Ok(None);
    }
    let common = load_common(&options, env, DEFAULT_PORT, "端口")?;
    let pick = |key, name| env.pick(options.get(key), name);
    let dns_ttl =
        pick("dnsTtl", "TUNNEL_DNS_TTL")?.map_or(Ok(DNS_TTL), |value| parse_integer(value, "DNS 缓存有效期"))?;
    let allow_target = pick("allowTarget", "TUNNEL_ALLOW_TARGET")?
        .map(|text| parse_fixed_target(text, "--allow-target"))
        .transpose()?;
    let udp = match options.get("udp") {
        None | Some("0") => false,
        Some("1") => true,
        Some(_) => return Err(Fault::plain("--udp 需要 0 或 1")),
    };
    let tun_helper = options.get("tunHelper").map(str::to_owned);
    let mtu = options.get("mtu").map_or(Ok(DEFAULT_MTU.into()), |value| parse_integer(value, "--mtu"))?;
    let mtu = u16::try_from(mtu).ok().filter(|_| valid_mtu(mtu));
    let mtu = mtu.ok_or_else(|| Fault::plain("--mtu 必须为 1280 至 9000"))?;
    if allow_target.is_some() && (udp || tun_helper.is_some()) {
        return Err(Fault::plain("--allow-target 只允许 TCP，不能启用 UDP 或 IP 隧道"));
    }
    if tun_helper.as_ref().is_some_and(|helper| !helper.starts_with('/')) {
        return Err(Fault::plain("--tun-helper 需要绝对路径"));
    }
    let token = load_token(options.get("tokenFile"), env)?;
    let cert = pick("certFile", "TUNNEL_TLS_CERT_FILE")?.filter(|path| !path.is_empty());
    let key = pick("keyFile", "TUNNEL_TLS_KEY_FILE")?.filter(|path| !path.is_empty());
    let (Some(cert), Some(key)) = (cert, key) else {
        return Err(Fault::plain(
            "TLS 服务器必须设置 --cert-file / --key-file（或 TUNNEL_TLS_CERT_FILE / TUNNEL_TLS_KEY_FILE）",
        ));
    };
    let tls = ServerTls::new(&read_file(cert)?, &read_file(key)?)?;
    let dns_ttl = Duration::from_secs(dns_ttl);
    let config = Config { common, token, tls, allow_target, udp, tun_helper, mtu, dns_ttl };
    // 组件能否执行等其余问题由出口自己检查。
    config.check()?;
    Ok(Some(config))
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

#[cfg(test)]
mod tests {
    use super::*;

    /// 限制目标是授权边界。写了但无效的值不能当作没有限制，也不能与数据报组合。
    #[test]
    fn target_limits_are_never_dropped_silently() {
        for (args, env, message) in [
            (&[][..], &[("TUNNEL_ALLOW_TARGET", "")][..], "--allow-target 需要主机:端口或 [IPv6]:端口"),
            (&["--allow-target="], &[], "--allow-target 需要主机:端口或 [IPv6]:端口"),
            (&["--allow-target=a.test:1", "--udp=1"], &[], "--allow-target 只允许 TCP，不能启用 UDP 或 IP 隧道"),
            (
                &["--tun-helper=/bin/sh"],
                &[("TUNNEL_ALLOW_TARGET", "a.test:1")],
                "--allow-target 只允许 TCP，不能启用 UDP 或 IP 隧道",
            ),
            (&["--udp=true"], &[], "--udp 需要 0 或 1"),
            (&["--tun-helper=bin/helper"], &[], "--tun-helper 需要绝对路径"),
            (&["--mtu=1279"], &[], "--mtu 必须为 1280 至 9000"),
            (&["--mtu=9001"], &[], "--mtu 必须为 1280 至 9000"),
        ] {
            let args = args.iter().map(|arg| (*arg).to_owned());
            let fault = load(args, &Env::from_iter(env.iter().copied())).err().unwrap();
            assert_eq!(fault.to_string(), message);
        }
    }
}
