//! 两端共用的配置来源。优先级为命令行、环境变量、默认值；环境变量为空串也算已设置。

use crate::{
    cli::{Options, parse_integer, parse_port, parse_timeout},
    fault::{Fault, Result, errno_name},
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use std::{
    collections::HashMap,
    ffi::{OsStr, OsString},
    fmt, io,
    time::Duration,
};

/// 握手阶段的期限：TLS 握手为绝对期限，协商与认证为空闲期限。
pub const HANDSHAKE: Duration = Duration::from_secs(30);
pub const CONNECT: Duration = Duration::from_secs(15);
pub const HEARTBEAT: Duration = Duration::from_secs(90);
pub const STALL: Duration = Duration::from_secs(300);
pub const MAX_CONNECTIONS: usize = 1024;
pub const TOKEN_LENGTH: usize = 32;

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

/// 隧道客户端凭据。不实现可打印的内容，避免进入日志和诊断。
#[derive(Clone, PartialEq, Eq)]
pub struct Token([u8; TOKEN_LENGTH]);

impl Token {
    pub fn new(bytes: [u8; TOKEN_LENGTH]) -> Self {
        Self(bytes)
    }

    /// 接受规范的 43 字符 base64url。规范性检查防止多种写法被当成同一凭据。
    pub fn parse(text: &str) -> Result<Self> {
        let shaped = text.len() == 43 && text.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
        if !shaped {
            return Err(Fault::plain("客户端凭据必须为 32 字节随机值的 base64url 编码（43 字符）"));
        }
        URL_SAFE_NO_PAD
            .decode(text)
            .ok()
            .and_then(|bytes| bytes.try_into().ok())
            .map(Self)
            .ok_or_else(|| Fault::plain("客户端凭据不是规范的 32 字节 base64url 编码"))
    }

    pub fn expose(&self) -> &[u8; TOKEN_LENGTH] {
        &self.0
    }
}

impl fmt::Debug for Token {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Token(..)")
    }
}

/// 读取配置指定的文件。错误带系统错误码与路径，不含文件内容。
pub fn read_file(path: &str) -> Result<Vec<u8>> {
    std::fs::read(path).map_err(|error| file_fault(&error, path))
}

pub fn file_fault(error: &io::Error, path: &str) -> Fault {
    let code = error.raw_os_error().and_then(errno_name).unwrap_or("EIO");
    let text = error.to_string();
    let reason = text.split(" (os error").next().unwrap_or_default().to_lowercase();
    Fault::new(code, format!("{code}: {reason}, open '{path}'"))
}

/// 凭据文件优先于环境变量中的凭据。文件只去掉末尾一个换行，其余字节参与格式校验。
pub fn load_token(file: Option<&str>, env: &Env) -> Result<Token> {
    let text = if let Some(path) = env.pick(file, "TUNNEL_TOKEN_FILE")? {
        let text = String::from_utf8_lossy(&read_file(path)?).into_owned();
        let trimmed = text.strip_suffix('\n').map(|text| text.strip_suffix('\r').unwrap_or(text));
        trimmed.unwrap_or(&text).to_owned()
    } else if let Some(text) = env.pick(None, "TUNNEL_TOKEN")? {
        text.to_owned()
    } else {
        return Err(Fault::plain("必须设置客户端凭据（--token-file / TUNNEL_TOKEN_FILE / TUNNEL_TOKEN）"));
    };
    Token::parse(&text)
}

/// 预期的服务器身份。允许与拨号地址不同；转发器不参与认证。
pub fn check_identity(identity: &str) -> Result<()> {
    // U+FEFF 不属于空白，但看不见，常随带 BOM 的文本一起复制进来。
    if identity.is_empty() || identity.contains(|c: char| c.is_whitespace() || "\0/@?#\\\u{feff}".contains(c)) {
        return Err(Fault::plain("TLS 服务器身份名称不合法").with_field("serverName"));
    }
    Ok(())
}

#[derive(Clone, Debug)]
pub struct Common {
    pub host: String,
    pub port: u16,
    pub connect: Duration,
    pub heartbeat: Duration,
    pub stall: Duration,
    /// 0 表示不限制。
    pub max_connections: usize,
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

    #[test]
    fn tokens_must_be_canonical() {
        let text = URL_SAFE_NO_PAD.encode([7u8; 32]);
        assert_eq!(Token::parse(&text).unwrap().expose(), &[7u8; 32]);
        assert!(Token::parse(&format!("{text}=")).unwrap_err().to_string().contains("43 字符"));
        // 最后一个字符只有 4 位有效，低 2 位非零就是另一种写法。
        let mut loose = text.into_bytes();
        *loose.last_mut().unwrap() = b'd';
        assert!(Token::parse(std::str::from_utf8(&loose).unwrap()).unwrap_err().to_string().contains("不是规范"));
        assert_eq!(format!("{:?}", Token::new([1; 32])), "Token(..)");
    }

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

    #[test]
    fn identities_must_be_visible_names_or_addresses() {
        for identity in ["exit.example.test", "localhost", "::1", "例子.test"] {
            assert_eq!(check_identity(identity), Ok(()), "{identity}");
        }
        for identity in
            ["", "local host", "\u{feff}localhost", "localhost\u{a0}", "local\0host", "user@host", "host/a", "a\\b"]
        {
            assert_eq!(check_identity(identity).unwrap_err().field.as_deref(), Some("serverName"), "{identity:?}");
        }
    }

    #[test]
    fn missing_files_report_the_path_but_never_content() {
        let fault = load_token(Some("/nonexistent/token"), &Env::default()).unwrap_err();
        assert_eq!(fault.to_string(), "ENOENT: no such file or directory, open '/nonexistent/token'");
        assert_eq!(fault.code(), "ENOENT");
    }
}
