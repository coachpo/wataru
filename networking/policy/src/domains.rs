//! 主机名的规范写法与域名分组。

use idna::{AsciiDenyList, domain_to_ascii_cow};
use std::{borrow::Cow, collections::HashSet, net::Ipv4Addr};
use twinferry_base::{Fault, Result};

/// 规则文本里的空白。计入 U+FEFF：IDNA 会忽略它，留到后面就成了看不见的别名。
/// 不计入 U+0085：它是控制字符，由域名格式检查拒绝。
pub(crate) fn is_space(c: char) -> bool {
    c == '\u{feff}' || (c.is_whitespace() && c != '\u{85}')
}

pub(crate) fn is_blank(text: &str) -> bool {
    text.chars().all(is_space)
}

/// 主机名的规范写法：小写 ASCII，去掉一个末尾的根点；`127.1`、`0x7f000001` 这类数字主机名变成
/// 点分 IPv4，否则它们能绕过回环保护。根域保持为 `.`。
///
/// 需要比较或记录主机名的模块都用这一个函数，各自转换会让同一个目标得到不同结论。
pub fn normalize_host(host: &str) -> Result<String> {
    normalize(host).map(Cow::into_owned)
}

pub(crate) fn normalize(host: &str) -> Result<Cow<'_, str>> {
    // 绝大多数请求和词条已经是规范写法，逐步转换会成倍增加加载时间。末段以字母开头就不是 IPv4 的另一种写法。
    if check_labels(host).is_some_and(|first| first.is_ascii_lowercase()) {
        return Ok(host.into());
    }
    // 不把 URL 截成一个看似有效的主机。
    if host.contains(|c| matches!(c, '\0' | '/' | '#' | '?' | '@' | '\\' | '%' | ':' | '[' | ']') || is_space(c)) {
        return Err(Fault::plain("需要域名或 IP，不是 URL"));
    }
    if host == "." {
        return Ok(host.into());
    }
    to_ascii(host).filter(|name| check_labels(name).is_some()).ok_or_else(|| Fault::plain("域名格式错误"))
}

/// 检查总长和每个标签，都有效时返回末段的首字节。保留 DNS-SD 的下划线和 DNS 查询中的通配标签。
fn check_labels(name: &str) -> Option<u8> {
    let (mut length, mut first) = (0, 0);
    for byte in name.bytes() {
        if byte == b'.' && length > 0 {
            length = 0;
            continue;
        }
        if length == 63 || !matches!(byte, b'a'..=b'z' | b'0'..=b'9' | b'_' | b'*' | b'-') {
            return None;
        }
        if length == 0 {
            first = byte;
        }
        length += 1;
    }
    (length > 0 && name.len() <= 253).then_some(first)
}

/// WHATWG 的主机解析。结果里若还有禁用的 ASCII 字符，由调用方的标签检查拒绝。
///
/// 全为 ASCII 的名称不经过 IDNA，其中的 `xn--` 标签原样保留、不解码校验：名称是否存在由 DNS 决定，
/// 一条不合 IDNA 的词条也不该使整个规则库失效。
fn to_ascii(host: &str) -> Option<Cow<'_, str>> {
    let mut name = if !host.is_ascii() {
        domain_to_ascii_cow(host.as_bytes(), AsciiDenyList::URL).ok()?
    } else if host.bytes().any(|byte| byte.is_ascii_uppercase()) {
        host.to_ascii_lowercase().into()
    } else {
        host.into()
    };
    match &mut name {
        Cow::Borrowed(name) => *name = name.strip_suffix('.').unwrap_or(name),
        Cow::Owned(name) if name.ends_with('.') => _ = name.pop(),
        Cow::Owned(_) => {}
    }
    let last = name.rsplit('.').next().unwrap_or_default();
    // 只看写法。数值大到放不进地址的也是数字，不能因此当成普通域名放行。
    let is_number = match last.strip_prefix("0x") {
        Some(digits) => digits.bytes().all(|byte| byte.is_ascii_hexdigit()),
        None => !last.is_empty() && last.bytes().all(|byte| byte.is_ascii_digit()),
    };
    if is_number { numeric_host(&name).map(|ip| ip.to_string().into()) } else { Some(name) }
}

/// 末段是数字的主机名必须整体是一个 IPv4 地址，最后一段填满剩余的字节。
fn numeric_host(name: &str) -> Option<Ipv4Addr> {
    let parts = name.split('.').map(number).collect::<Option<Vec<_>>>()?;
    let (last, octets) = parts.split_last()?;
    let room = 32u32.checked_sub(8 * octets.len() as u32).filter(|room| *room > 0)?;
    if octets.iter().any(|octet| *octet > 255) || last >> room != 0 {
        return None;
    }
    let high = octets.iter().fold(0, |high, octet| high << 8 | octet);
    Some(Ipv4Addr::from_bits((high << room | last) as u32))
}

/// 十进制、`0` 开头的八进制或 `0x` 开头的十六进制数。写法不对或超出 64 位时没有结果。
fn number(text: &str) -> Option<u64> {
    let (digits, radix) = match text.strip_prefix("0x") {
        Some("") => return Some(0),
        Some(digits) => (digits, 16),
        None if text.len() > 1 && text.starts_with('0') => (text, 8),
        None => (text, 10),
    };
    // 解析函数接受正号，这里不能。
    if digits.starts_with('+') { None } else { u64::from_str_radix(digits, radix).ok() }
}

/// 规则里的域名：规范写法，且不是 IP、通配符或根域。
pub fn domain(text: &str) -> Result<Cow<'_, str>> {
    let name = normalize(text)?;
    if name.contains('*') || name == "." || name.parse::<Ipv4Addr>().is_ok() {
        return Err(Fault::plain("需要不含通配符的域名"));
    }
    Ok(name)
}

/// 名称就是该后缀，或者是它的子域。只按完整标签比较。
pub fn matches_suffix(name: &str, suffix: &str) -> bool {
    name.strip_suffix(suffix).is_some_and(|rest| rest.is_empty() || rest.ends_with('.'))
}

/// 一组域名。普通条目匹配自身和子域，`full:` 条目只匹配该名称。
#[derive(Debug)]
pub struct SiteGroup {
    suffixes: HashSet<Box<str>>,
    exact: HashSet<Box<str>>,
}

impl SiteGroup {
    /// 任何一条无效都使整组失败。
    pub fn new(entries: &[&str]) -> Result<Self> {
        let mut group = Self { suffixes: HashSet::with_capacity(entries.len()), exact: HashSet::new() };
        for entry in entries {
            match entry.strip_prefix("full:") {
                Some(name) => group.exact.insert(domain(name)?.into()),
                None => group.suffixes.insert(domain(entry)?.into()),
            };
        }
        Ok(group)
    }

    /// `name` 须为规范写法。
    pub fn has(&self, name: &str) -> bool {
        let mut rest = Some(name);
        while let Some(suffix) = rest {
            if self.suffixes.contains(suffix) {
                return true;
            }
            rest = suffix.split_once('.').map(|(_, parent)| parent);
        }
        self.exact.contains(name)
    }

    /// 是否有名称同时属于本组和该后缀。
    pub fn intersects_suffix(&self, suffix: &str) -> bool {
        self.has(suffix) || self.names().any(|name| matches_suffix(name, suffix))
    }

    pub fn intersects(&self, other: &Self) -> bool {
        self.names().any(|name| other.has(name)) || other.names().any(|name| self.has(name))
    }

    fn names(&self) -> impl Iterator<Item = &str> {
        self.suffixes.iter().chain(&self.exact).map(|name| &**name)
    }
}
