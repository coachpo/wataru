//! 命令行选项与数值解析。支持 `--flag value` 和 `--flag=value`，重复时后者生效。

use crate::fault::{Fault, Result};
use std::collections::HashMap;

/// 超过此值的毫秒数在两端都不合法，协议字段也以它为上限。
pub const MAX_TIMEOUT_MS: u64 = 2_147_483_647;
/// 整数参数的上限，也是 JSON 数值能精确表示的最大整数。
const MAX_INTEGER: u64 = (1 << 53) - 1;

/// 只取布尔值的结果字段。
const SWITCHES: &[&str] = &["help"];

#[derive(Debug, Default)]
pub struct Options(HashMap<&'static str, String>);

impl Options {
    /// `flags` 把每种写法映射到结果字段。未知选项只回显等号之前的部分，避免泄露误传的秘密。
    pub fn parse(args: impl IntoIterator<Item = String>, flags: &[(&str, &'static str)]) -> Result<Self> {
        let mut found = HashMap::new();
        let mut args = args.into_iter();
        while let Some(arg) = args.next() {
            let (flag, inline) = match arg.split_once('=') {
                Some((flag, value)) => (flag, Some(value)),
                None => (arg.as_str(), None),
            };
            let Some((_, key)) = flags.iter().find(|(name, _)| *name == flag) else {
                return Err(Fault::plain(format!("未知参数 {flag}")));
            };
            let value = if SWITCHES.contains(key) {
                String::new()
            } else if let Some(value) = inline {
                value.to_owned()
            } else {
                args.next().ok_or_else(|| Fault::plain(format!("参数 {flag} 缺少取值")))?
            };
            found.insert(*key, value);
        }
        Ok(Self(found))
    }

    pub fn get(&self, key: &str) -> Option<&str> {
        self.0.get(key).map(String::as_str)
    }

    pub fn has(&self, key: &str) -> bool {
        self.0.contains_key(key)
    }
}

pub fn parse_integer(value: &str, name: &str) -> Result<u64> {
    let decimal = !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit());
    decimal
        .then(|| value.parse().ok())
        .flatten()
        .filter(|number| *number <= MAX_INTEGER)
        .ok_or_else(|| Fault::plain(format!("{name}不合法: {value}")))
}

pub fn parse_port(value: &str, name: &str) -> Result<u16> {
    u16::try_from(parse_integer(value, name)?).map_err(|_| Fault::plain(format!("{name}不合法: {value}")))
}

pub fn parse_timeout(value: &str, name: &str) -> Result<u64> {
    let ms = parse_integer(value, name)?;
    if ms == 0 {
        return Err(Fault::plain(format!("{name}不合法: {value}")));
    }
    if ms > MAX_TIMEOUT_MS {
        return Err(Fault::plain(format!("{name}超过定时器范围: {value}")));
    }
    Ok(ms)
}

#[cfg(test)]
mod tests {
    use super::*;

    const FLAGS: &[(&str, &str)] = &[("-p", "port"), ("--port", "port"), ("--help", "help")];

    fn parse(args: &[&str]) -> Result<Options> {
        Options::parse(args.iter().map(|arg| arg.to_string()), FLAGS)
    }

    #[test]
    fn accepts_both_spellings_and_lets_the_last_one_win() {
        let options = parse(&["-p", "1", "--port=2=3", "--help=x"]).unwrap();
        assert_eq!(options.get("port"), Some("2=3"));
        assert!(options.has("help"));
        assert_eq!(parse(&["--port", "-1"]).unwrap().get("port"), Some("-1"));
    }

    #[test]
    fn never_echoes_a_value_passed_to_an_unknown_flag() {
        assert_eq!(parse(&["--token=secret"]).unwrap_err().to_string(), "未知参数 --token");
        assert_eq!(parse(&["--port"]).unwrap_err().to_string(), "参数 --port 缺少取值");
    }

    #[test]
    fn numbers_are_plain_decimal_within_the_shared_range() {
        assert_eq!(parse_integer("007", "连接上限").unwrap(), 7);
        for invalid in ["", "-1", "1.5", "+1", "1e3", " 1", "9007199254740992"] {
            assert_eq!(
                parse_integer(invalid, "连接上限").unwrap_err().to_string(),
                format!("连接上限不合法: {invalid}")
            );
        }
        assert_eq!(parse_port("65536", "端口").unwrap_err().to_string(), "端口不合法: 65536");
        assert_eq!(parse_timeout("0", "连接超时(毫秒)").unwrap_err().to_string(), "连接超时(毫秒)不合法: 0");
        assert_eq!(
            parse_timeout("2147483648", "连接超时(毫秒)").unwrap_err().to_string(),
            "连接超时(毫秒)超过定时器范围: 2147483648"
        );
    }
}
