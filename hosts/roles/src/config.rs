//! 角色共用的配置来源。优先级为命令行、环境变量、默认值；环境变量为空串也算已设置。

use crate::cli::{Options, parse_integer, parse_port, parse_timeout};
use std::{
    collections::HashMap,
    ffi::{OsStr, OsString},
    time::Duration,
};
use wataru_base::{
    Fault, Result,
    config::{CONNECT, Common, HEARTBEAT, MAX_CONNECTIONS, STALL, Token},
};

/// 进程环境的快照。测试传入自己的变量，不改写整个进程的环境。
#[derive(Clone, Debug, Default)]
pub struct Env(HashMap<OsString, OsString>);

impl Env {
    pub fn process() -> Self {
        std::env::vars_os().collect()
    }

    /// 命令行未指定时才检查环境值的编码。无法解码的限制不能当作没有设置。
    pub fn pick<'a>(&'a self, option: Option<&'a str>, name: &str) -> Result<Option<&'a str>> {
        if option.is_some() {
            return Ok(option);
        }
        let Some(value) = self.0.get(OsStr::new(name)) else { return Ok(None) };
        value.to_str().map(Some).ok_or_else(|| Fault::plain(format!("环境变量 {name} 的值不是有效的 UTF-8")))
    }
}

impl<K: Into<OsString>, V: Into<OsString>> FromIterator<(K, V)> for Env {
    fn from_iter<I: IntoIterator<Item = (K, V)>>(items: I) -> Self {
        Self(items.into_iter().map(|(k, v)| (k.into(), v.into())).collect())
    }
}

/// 凭据文件优先于环境变量中的凭据。
pub fn load_token(file: Option<&str>, env: &Env) -> Result<Token> {
    if let Some(path) = env.pick(file, "TUNNEL_TOKEN_FILE")? {
        return Token::load(path);
    }
    match env.pick(None, "TUNNEL_TOKEN")? {
        Some(text) => Token::parse(text),
        None => Err(Fault::plain("必须设置客户端凭据（--token-file / TUNNEL_TOKEN_FILE / TUNNEL_TOKEN）")),
    }
}

pub fn load_common(options: &Options, env: &Env, default_port: u16, port_name: &str) -> Result<Common> {
    let pick = |key, name| env.pick(options.get(key), name);
    let host = pick("host", "TUNNEL_HOST")?.unwrap_or("127.0.0.1").to_owned();
    if host.is_empty() {
        // 空串在系统接口里表示全部地址。没有写明的地址不能扩大监听范围。
        return Err(Fault::plain("监听地址不能为空").with_field("listenHost"));
    }
    let port = pick("port", "TUNNEL_PORT")?.map_or(Ok(default_port), |value| parse_port(value, port_name))?;
    let limit = |key, name, default: Duration, label| {
        pick(key, name)?.map_or(Ok(default), |value| parse_timeout(value, label).map(Duration::from_millis))
    };
    Ok(Common {
        host,
        port,
        connect: limit("connectTimeoutMs", "TUNNEL_CONNECT_TIMEOUT_MS", CONNECT, "连接超时(毫秒)")?,
        heartbeat: limit("heartbeatTimeoutMs", "TUNNEL_HEARTBEAT_TIMEOUT_MS", HEARTBEAT, "隧道存活超时(毫秒)")?,
        stall: limit("stallTimeoutMs", "TUNNEL_STALL_TIMEOUT_MS", STALL, "无进展超时(毫秒)")?,
        max_connections: pick("maxConnections", "TUNNEL_MAX_CONNECTIONS")?.map_or(
            Ok::<_, Fault>(MAX_CONNECTIONS),
            |value| {
                let count = parse_integer(value, "连接上限")?;
                Ok(usize::try_from(count).unwrap_or(usize::MAX))
            },
        )?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};

    #[test]
    fn the_command_line_wins_over_the_environment() {
        let env = Env::from_iter([("TUNNEL_PORT", "1000"), ("TUNNEL_CONNECT_TIMEOUT_MS", "20")]);
        let options = Options::parse(["--port=2000".to_owned()], &[("--port", "port")]).unwrap();
        let common = load_common(&options, &env, 57723, "端口").unwrap();
        assert_eq!((common.port, common.connect, common.stall), (2000, Duration::from_millis(20), STALL));
        let empty = Env::from_iter([("TUNNEL_PORT", "")]);
        assert_eq!(load_common(&Options::default(), &empty, 1, "端口").unwrap_err().to_string(), "端口不合法: ");
    }

    /// cloudflared 也使用 `TUNNEL_TOKEN`，终端里残留的连接器令牌不能顶替写明的凭据文件。
    #[test]
    fn a_token_file_outranks_every_environment_value() {
        let path = std::env::temp_dir().join(format!("token-{}", std::process::id()));
        std::fs::write(&path, format!("{}\r\n", URL_SAFE_NO_PAD.encode([9u8; 32]))).unwrap();
        let file = path.to_str().unwrap();
        for (given, env) in [
            (Some(file), Env::from_iter([("TUNNEL_TOKEN", "connector")])),
            (Some(file), Env::from_iter([("TUNNEL_TOKEN_FILE", "/nonexistent"), ("TUNNEL_TOKEN", "connector")])),
            (None, Env::from_iter([("TUNNEL_TOKEN_FILE", file), ("TUNNEL_TOKEN", "connector")])),
        ] {
            assert_eq!(load_token(given, &env).unwrap().expose(), &[9; 32]);
        }
        std::fs::remove_file(&path).unwrap();
    }
}
