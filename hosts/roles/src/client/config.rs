//! 本地入口的命令行与环境变量。

use crate::{
    cli::Options,
    config::{Env, load_common, load_token},
};
use serde_json::{Value, json};
use wataru_base::{
    Fault, Result, Target,
    addr::{parse_authority, parse_fixed_target},
    config::{Common, read_file},
};
use wataru_client::Settings;
use wataru_config::{Configuration, Endpoint, Inbound, Route, RoutePolicy, Selection, Transport};
use wataru_policy::PolicyProfile;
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

/// 命令行描述的入口：只有一个出口、一条直接拨号的线路。
pub struct CommandLine {
    pub settings: Settings,
    /// `--server` 的原文，只用于日志。
    pub server: String,
}

/// 只要求显示帮助时返回 `None`。
pub fn load(args: impl IntoIterator<Item = String>, env: &Env) -> Result<Option<CommandLine>> {
    let options = Options::parse(args, FLAGS)?;
    if options.has("help") {
        return Ok(None);
    }
    let pick = |key: &str, name: &str| options.get(key).or_else(|| env.get(name));
    let text = pick("server", "TUNNEL_SERVER").unwrap_or_default().to_owned();
    if text.is_empty() {
        return Err(Fault::plain("缺少服务器地址：--server <主机[:端口]>"));
    }
    let server = parse_authority(&text, Some(DEFAULT_SERVER_PORT));
    let server = server.ok_or_else(|| Fault::plain(format!("服务器地址不合法: {text}")))?;
    let target = pick("target", "TUNNEL_TARGET").map(|text| parse_fixed_target(text, "--target")).transpose()?;
    let common = load_common(&options, env, DEFAULT_PORT, "本地监听端口")?;
    let token = load_token(options.get("tokenFile"), env)?;
    let name = pick("servername", "TUNNEL_TLS_SERVER_NAME").unwrap_or(&server.host);
    let ca_file = pick("caFile", "TUNNEL_TLS_CA_FILE").filter(|path| !path.is_empty());
    let identity = Identity::load(name, ca_file, token)?;
    let policy = match options.get("policyFile") {
        Some(file) => {
            let policy: Value =
                serde_json::from_slice(&read_file(file)?).map_err(|error| Fault::plain(error.to_string()))?;
            Some(policy)
        }
        None => None,
    };
    // 没有给出规则时全部交给唯一的出口，也不为了选路额外建立连接。
    let filtered = policy.is_some();
    let settings = Settings {
        identities: [(EXIT.to_owned(), identity)].into(),
        unfiltered: !filtered,
        monitor: filtered,
        ..Settings::new(configuration(&common, server, target, policy))
    };
    Ok(Some(CommandLine { settings, server: text }))
}

const EXIT: &str = "exit";

fn configuration(common: &Common, server: Target, target: Option<Target>, policy: Option<Value>) -> Configuration {
    let millis = |limit: std::time::Duration| limit.as_millis() as u64;
    let transport = Transport::Tcp { dial_host: server.host, dial_port: server.port };
    let endpoint = Endpoint {
        id: EXIT.into(),
        name: String::new(),
        server_name: String::new(),
        ca_file: None,
        token_file: String::new(),
    };
    Configuration {
        inbound: Inbound {
            listen_host: common.host.clone(),
            listen_port: common.port,
            fixed_target: target.map(|target| target.to_string()),
            connect_timeout_ms: millis(common.connect),
            heartbeat_timeout_ms: millis(common.heartbeat),
            stall_timeout_ms: millis(common.stall),
            max_connections: common.max_connections as u64,
        },
        endpoints: vec![endpoint],
        routes: vec![Route { id: "tcp".into(), endpoint_id: EXIT.into(), name: String::new(), transport }],
        selection: Selection {
            direct: false,
            endpoint_id: Some(EXIT.into()),
            route_id: Some("tcp".into()),
            policy: RoutePolicy::Locked,
        },
        policy: PolicyProfile::from(policy.unwrap_or_else(|| json!({"mode": "proxy"}))),
        ..Configuration::local()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wataru_base::config::Token;
    use wataru_config::Plan;

    fn load_with(args: &[&str]) -> Result<CommandLine> {
        let token = Token::new([7; 32]).to_file_text();
        let env = Env::from_iter([("TUNNEL_TOKEN", token.trim())]);
        load(args.iter().map(|arg| (*arg).to_owned()), &env).map(Option::unwrap)
    }

    #[test]
    fn a_command_line_is_one_locked_line() {
        let CommandLine { settings, server } =
            load_with(&["--server", "exit.test", "-p", "0", "--stall-timeout=7"]).unwrap();
        assert_eq!(server, "exit.test");
        assert!(settings.unfiltered && !settings.monitor);
        assert_eq!(&*settings.identities["exit"].name, "exit.test");
        let inbound = &settings.configuration.inbound;
        assert_eq!((inbound.listen_port, inbound.stall_timeout_ms, &inbound.fixed_target), (0, 7, &None));
        let plan = Plan::new(settings.configuration).unwrap();
        assert_eq!(plan.routes()[0].host(), Some("exit.test"));
        assert_eq!(plan.routes()[0].transport, Transport::Tcp { dial_host: "exit.test".into(), dial_port: 57723 });
    }

    #[test]
    fn mistakes_are_reported_before_anything_starts() {
        for (args, message) in [
            (&[][..], "缺少服务器地址：--server <主机[:端口]>"),
            (&["--server", "a b"], "服务器地址不合法: a b"),
            (&["--server", "exit.test", "--target", "a"], "--target 需要主机:端口或 [IPv6]:端口"),
            (&["--server", "exit.test", "--token=x"], "未知参数 --token"),
        ] {
            assert_eq!(load_with(args).err().unwrap().to_string(), message);
        }
    }
}
