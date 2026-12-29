//! 本地入口的命令行与环境变量。

use wataru_base::{
    Fault, Result, Target,
    addr::{parse_authority, parse_fixed_target},
    cli::Options,
    config::{Common, Env, load_common, load_token},
};
use wataru_tunnel::open::Identity;

const DEFAULT_PORT: u16 = 57724;
const DEFAULT_SERVER_PORT: u16 = 57723;

const FLAGS: &[(&str, &str)] = &[
    ("-s", "server"),
    ("--server", "server"),
    ("--target", "target"),
    ("--policy-file", "policyFile"),
    ("--token-file", "tokenFile"),
    ("--ca-file", "caFile"),
    ("--server-name", "servername"),
    ("-p", "port"),
    ("--port", "port"),
    ("-h", "host"),
    ("--host", "host"),
    ("--connect-timeout", "connectTimeoutMs"),
    ("--heartbeat-timeout", "heartbeatTimeoutMs"),
    ("--stall-timeout", "stallTimeoutMs"),
    ("--max-connections", "maxConnections"),
    ("--help", "help"),
];

pub const HELP: &str = "\
用法: wataru-core client --server <主机[:端口]> --token-file <凭据文件> [选项]

默认在同一端口提供 SOCKS5、普通 HTTP 和 CONNECT 代理；指定 --target 时仅转发原始 TCP。
默认由出口解析并连接。启用分流时，只有直连使用本地解析。IPv6 目标写作 [IPv6]:端口。

  -s, --server <主机[:端口]>  实际拨号地址，转发时填写入口本地转发端口（默认 57723）
      --target <主机:端口>    固定 TCP 目标（可选，不限制出口凭据范围）
      --policy-file <路径>    手动代理使用的 PolicyProfile JSON；不改变固定 TCP 目标
      --token-file <路径>    32 字节随机凭据的 base64url 文件（43 字符）
      --ca-file <路径>       私有 CA 文件；省略时使用内置的公共 CA 信任
      --server-name <DNS名或IP> 预期 TLS 身份，独立于本地转发端口的地址
  -p, --port <端口>           本地监听端口（默认 57724）
  -h, --host <地址>           本地监听地址（默认 127.0.0.1）
      --connect-timeout <毫秒> 拨号、隧道握手与目标应答的共同期限（默认 15000）
      --heartbeat-timeout <毫秒> 隧道存活超时（默认 90000）
      --stall-timeout <毫秒> 背压、半关闭及普通 HTTP 无进展超时（默认 300000）
      --max-connections <数量> 并发连接上限（默认 1024，0 表示不限制）
      --help                  显示本帮助

也可用 TUNNEL_TOKEN_FILE / TUNNEL_TOKEN / TUNNEL_TLS_CA_FILE / TUNNEL_TLS_SERVER_NAME，
以及 TUNNEL_SERVER / TUNNEL_TARGET / TUNNEL_PORT / TUNNEL_HOST / TUNNEL_CONNECT_TIMEOUT_MS / TUNNEL_MAX_CONNECTIONS。
存活与无进展期限可用 TUNNEL_HEARTBEAT_TIMEOUT_MS / TUNNEL_STALL_TIMEOUT_MS。
仅接受 TLS 1.3 与 wataru/tcp-1，必须验证服务器身份并提供独立凭据。
";

pub struct Config {
    pub common: Common,
    /// 实际拨号地址。由监管者管理线路时没有固定地址。
    pub server: Option<Target>,
    /// `--server` 的原文，只用于日志。
    pub server_text: String,
    /// 固定 TCP 目标。设置后不再接受代理协商。
    pub target: Option<Target>,
    pub policy_file: Option<String>,
    pub identity: Identity,
}

impl Config {
    /// 只要求显示帮助时返回 `None`。`managed` 表示拨号地址由线路状态给出。
    pub fn load(args: impl IntoIterator<Item = String>, env: &Env, managed: bool) -> Result<Option<Self>> {
        let options = Options::parse(args, FLAGS)?;
        if options.has("help") {
            return Ok(None);
        }
        let pick = |key, name| env.pick(options.get(key), name);
        let (server, server_text) = if managed {
            (None, String::new())
        } else {
            let text = pick("server", "TUNNEL_SERVER")?
                .filter(|text| !text.is_empty())
                .ok_or_else(|| Fault::plain("缺少服务器地址：--server <主机[:端口]>"))?;
            let server = parse_authority(text, Some(DEFAULT_SERVER_PORT))
                .ok_or_else(|| Fault::plain(format!("服务器地址不合法: {text}")))?;
            (Some(server), text.to_owned())
        };
        let target = pick("target", "TUNNEL_TARGET")?.map(|text| parse_fixed_target(text, "--target")).transpose()?;
        let common = load_common(&options, env, DEFAULT_PORT, "本地监听端口")?;
        let token = load_token(options.get("tokenFile"), env)?;
        let host = server.as_ref().map(|server| server.host.as_str());
        let name = pick("servername", "TUNNEL_TLS_SERVER_NAME")?.or(host).unwrap_or_default();
        let ca_file = pick("caFile", "TUNNEL_TLS_CA_FILE")?.filter(|path| !path.is_empty());
        let identity = Identity::load(name, ca_file, token)?;
        let policy_file = options.get("policyFile").map(str::to_owned);
        Ok(Some(Self { common, server, server_text, target, policy_file, identity }))
    }
}
