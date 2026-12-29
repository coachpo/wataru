//! 两端共用的参数、凭据与文件读取。

use crate::fault::{Fault, Result, errno_name};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use std::{fmt, io, time::Duration};

/// 握手阶段的期限：TLS 握手为绝对期限，协商与认证为空闲期限。
pub const HANDSHAKE: Duration = Duration::from_secs(30);
pub const CONNECT: Duration = Duration::from_secs(15);
pub const HEARTBEAT: Duration = Duration::from_secs(90);
pub const STALL: Duration = Duration::from_secs(300);
pub const MAX_CONNECTIONS: usize = 1024;
pub const TOKEN_LENGTH: usize = 32;
/// 期限的上限，协议字段也以它为界。
pub const MAX_TIMEOUT_MS: u64 = 2_147_483_647;
/// IP 隧道的 MTU，下限是 IPv6 的最小值。
pub const DEFAULT_MTU: u16 = 1280;
const MAX_MTU: u16 = 9000;

pub fn valid_mtu(mtu: u64) -> bool {
    (u64::from(DEFAULT_MTU)..=u64::from(MAX_MTU)).contains(&mtu)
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

    /// 从文件读取。只去掉末尾一个换行，其余字节参与格式校验。
    pub fn load(path: &str) -> Result<Self> {
        let text = String::from_utf8_lossy(&read_file(path)?).into_owned();
        let trimmed = text.strip_suffix('\n').map(|text| text.strip_suffix('\r').unwrap_or(text));
        Self::parse(trimmed.unwrap_or(&text))
    }

    pub fn expose(&self) -> &[u8; TOKEN_LENGTH] {
        &self.0
    }

    /// 写入凭据文件的内容，[`Token::load`] 可以读回。
    pub fn to_file_text(&self) -> String {
        format!("{}\n", URL_SAFE_NO_PAD.encode(self.0))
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

impl Default for Common {
    fn default() -> Self {
        Self {
            host: "127.0.0.1".into(),
            port: 0,
            connect: CONNECT,
            heartbeat: HEARTBEAT,
            stall: STALL,
            max_connections: MAX_CONNECTIONS,
        }
    }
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
    fn token_files_lose_only_one_trailing_line_break() {
        let path = std::env::temp_dir().join(format!("token-load-{}", std::process::id()));
        std::fs::write(&path, Token::new([9; 32]).to_file_text()).unwrap();
        assert_eq!(Token::load(path.to_str().unwrap()).unwrap().expose(), &[9; 32]);
        let text = URL_SAFE_NO_PAD.encode([9u8; 32]);
        for (ending, accepted) in [("", true), ("\n", true), ("\r\n", true), ("\n\n", false), (" ", false)] {
            std::fs::write(&path, format!("{text}{ending}")).unwrap();
            assert_eq!(Token::load(path.to_str().unwrap()).is_ok(), accepted, "{ending:?}");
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
        let fault = Token::load("/nonexistent/token").unwrap_err();
        assert_eq!(fault.to_string(), "ENOENT: no such file or directory, open '/nonexistent/token'");
        assert_eq!(fault.code(), "ENOENT");
    }
}
