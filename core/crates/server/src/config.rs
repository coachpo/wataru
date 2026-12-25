//! 出口的命令行与环境变量。

use rustix::fs::{Access, access};
use std::{io, path::Path, time::Duration};
use twinferry_base::{
    Fault, Result, Target,
    addr::parse_fixed_target,
    cli::{Options, parse_integer},
    config::{Common, Env, Token, file_fault, load_common, load_token, read_file},
};
use twinferry_tls::ServerTls;
use twinferry_tunnel::packet::{Capabilities, DEFAULT_MTU, Grant, valid_mtu};

const DEFAULT_PORT: u16 = 57723;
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
用法: twinferry-core server [选项]

TwinFerry 出口：认证后转发 TCP、可选 UDP 或原始 IP 包。不提供本地 SOCKS5/HTTP 代理。

  -p, --port <端口>             监听端口（默认 57723）
  -h, --host <地址>             监听地址（默认 127.0.0.1）
      --token-file <路径>      32 字节随机客户端凭据的 base64url 文件
      --cert-file <路径>       服务器 PEM 证书链（必填）
      --key-file <路径>        对应 PEM 私钥（必填，权限应为 600）
      --allow-target <主机:端口> 仅允许此 TCP 目标（默认不限）；域名不区分大小写，拒绝时不查 DNS
                               IPv6 写作 [IPv6]:端口，仅支持十六进制分组及 ::
      --udp <0|1>              启用 UDP 数据报转发（默认 0）
      --tun-helper <绝对路径>   指定 Linux twinferry-tun，启用 IP 隧道（默认关闭）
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
仅接受 TLS 1.3：TCP 用 simple-tunnel/6，能力探测、UDP 与 IP 用 twinferry/7。
";

pub struct Config {
    pub common: Common,
    pub token: Token,
    pub tls: ServerTls,
    pub allow_target: Option<Target>,
    pub udp: bool,
    pub tun_helper: Option<String>,
    pub mtu: u16,
    pub dns_ttl: Duration,
}

impl Config {
    /// 只要求显示帮助时返回 `None`。
    pub fn load(args: impl IntoIterator<Item = String>, env: &Env) -> Result<Option<Self>> {
        let options = Options::parse(args, FLAGS)?;
        if options.has("help") {
            return Ok(None);
        }
        let common = load_common(&options, env, DEFAULT_PORT, "端口")?;
        let pick = |key: &str, name: &str| options.get(key).or_else(|| env.get(name));
        let dns_ttl =
            pick("dnsTtl", "TUNNEL_DNS_TTL").map_or(Ok(DNS_TTL), |value| parse_integer(value, "DNS 缓存有效期"))?;
        let allow_target = pick("allowTarget", "TUNNEL_ALLOW_TARGET")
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
        if let Some(helper) = &tun_helper {
            if !Path::new(helper).is_absolute() {
                return Err(Fault::plain("--tun-helper 需要绝对路径"));
            }
            access(helper, Access::EXEC_OK).map_err(|error| file_fault(&io::Error::from(error), helper))?;
        }
        let token = load_token(options.get("tokenFile"), env)?;
        let identity = [("certFile", "TUNNEL_TLS_CERT_FILE"), ("keyFile", "TUNNEL_TLS_KEY_FILE")]
            .map(|(key, name)| pick(key, name).filter(|path| !path.is_empty()));
        let [Some(cert), Some(key)] = identity else {
            return Err(Fault::plain(
                "TLS 服务器必须设置 --cert-file / --key-file（或 TUNNEL_TLS_CERT_FILE / TUNNEL_TLS_KEY_FILE）",
            ));
        };
        let tls = ServerTls::new(&read_file(cert)?, &read_file(key)?)?;
        let dns_ttl = Duration::from_secs(dns_ttl);
        Ok(Some(Self { common, token, tls, allow_target, udp, tun_helper, mtu, dns_ttl }))
    }

    /// 数据报 RESULT 附带的能力。限定单一 TCP 目标时不允许 UDP 或 IP，配置阶段已拒绝这种组合。
    pub fn grant(&self) -> Grant {
        Grant { capabilities: Capabilities { udp: self.udp, ip: self.tun_helper.is_some() }, mtu: self.mtu }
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
            let fault = Config::load(args, &Env::from_iter(env.iter().copied())).err().unwrap();
            assert_eq!(fault.to_string(), message);
        }
    }
}
