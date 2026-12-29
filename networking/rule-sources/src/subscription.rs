//! 下载用户确认过的一个订阅地址。
//!
//! 地址里可能有访问令牌。结果中的失败原因只能是这里写明的固定文本，地址、请求头和底层错误都不外传。

use crate::tunnel;
use base64::{Engine, engine::general_purpose::STANDARD};
use serde::Serialize;
use serde_json::{Value, json};
use std::{
    future::Future,
    io::{self, Read, Write},
    net::IpAddr,
    process,
    sync::LazyLock,
    time::Duration,
};
use time::{Date, Month, PrimitiveDateTime, Time, macros::format_description};
use tokio::net::TcpStream;
use url::{Host, Url};
use wataru_base::{
    Abort, Fault, Result, Target,
    clock::{Tick, with_deadline},
    dial::Dial,
    resolve::{Addresses, Lookup, Resolver, literal},
};
use wataru_fetch::Connection;
use wataru_http1::{Framing, Headers, ResponseHead};
use wataru_policy::address::{Range, coalesce, contains, parse_ip, parse_range};
use wataru_tls::{Trust, WebTls};

const REQUEST_LIMIT: u64 = 16 * 1024;
const FILE_LIMIT: usize = 8 * 1024 * 1024;
const ANSWER_LIMIT: usize = 64 * 1024;
const HEAD_LIMIT: usize = 16 * 1024;
/// 覆盖解析、每一跳和全部正文。
const DEADLINE: Duration = Duration::from_secs(20);
const MAX_REDIRECTS: usize = 2;
/// 每个请求都带的字段。连接不复用；内容不压缩，收到的字节数才是实际大小。
const COMMON: [(&str, &str); 2] = [("Connection", "close"), ("Accept-Encoding", "identity")];

/// 加密 DNS 的地址与证书主机名。地址固定，不需要先解析它。
const RESOLVER_ADDRESS: &str = "1.1.1.1";
const RESOLVER_NAME: &str = "cloudflare-dns.com";

const INVALID_URL: &str = "订阅地址无效。";
const FILE_TOO_BIG: &str = "订阅超过 8 MiB。";
const ANSWER_TOO_BIG: &str = "加密 DNS 应答过大。";
const NOT_PUBLIC: &str = "订阅域名未解析到安全的公网地址。";
const TIMED_OUT: &str = "下载超时。";

/// 不是公网目标的地址：私有、保留、文档、组播与转换前缀。
static BLOCKED: LazyLock<Vec<Range>> = LazyLock::new(|| {
    ranges(&[
        "0.0.0.0/8",
        "10.0.0.0/8",
        "100.64.0.0/10",
        "127.0.0.0/8",
        "169.254.0.0/16",
        "172.16.0.0/12",
        "192.0.0.0/24",
        "192.0.2.0/24",
        "192.88.99.0/24",
        "192.168.0.0/16",
        "198.18.0.0/15",
        "198.51.100.0/24",
        "203.0.113.0/24",
        "224.0.0.0/3",
        "2001::/23",
        "2001:db8::/32",
        "2002::/16",
        "3fff::/20",
    ])
});
/// IPv6 只有这一段分配给公网。
static GLOBAL_V6: LazyLock<Vec<Range>> = LazyLock::new(|| ranges(&["2000::/3"]));

fn ranges(texts: &[&str]) -> Vec<Range> {
    coalesce(texts.iter().map(|text| parse_range(text).expect("内置网段格式正确")).collect())
}

/// 映射地址就是对应的 IPv4 目标，不能借 IPv6 的写法绕过检查。
fn is_public(ip: IpAddr) -> bool {
    let ip = ip.to_canonical();
    !contains(&BLOCKED, ip) && (ip.is_ipv4() || contains(&GLOBAL_V6, ip))
}

#[derive(Debug, PartialEq, Eq)]
enum Failure {
    /// 原样显示给用户。类型保证它不含运行时得到的内容。
    Shown(&'static str),
    /// 网络、协议或证书错误。
    Other,
}

impl From<Fault> for Failure {
    fn from(_: Fault) -> Self {
        Self::Other
    }
}

/// 一次下载的结果。
#[derive(Debug, PartialEq, Eq)]
enum Outcome {
    File {
        data: Vec<u8>,
        cache: Validators,
    },
    /// 原地址的内容与上次相同。
    NotModified(Validators),
}

/// 下次向同一地址发条件请求时使用的校验器。
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
struct Validators {
    #[serde(skip_serializing_if = "Option::is_none")]
    etag: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    last_modified: Option<String>,
}

impl Validators {
    /// 丢弃格式不符的内容。它们会原样写进请求头，不能带有换行等字符。
    fn new(etag: Option<&str>, last_modified: Option<&str>) -> Self {
        Self {
            etag: etag.filter(|text| is_etag(text)).map(str::to_owned),
            last_modified: last_modified.filter(|text| is_http_date(text)).map(str::to_owned),
        }
    }
}

fn is_etag(text: &str) -> bool {
    let quoted = text.strip_prefix("W/").unwrap_or(text);
    let tag = quoted.strip_prefix('"').and_then(|rest| rest.strip_suffix('"'));
    tag.is_some_and(|tag| tag.len() <= 256 && tag.bytes().all(|byte| matches!(byte, b'!' | b'#'..=b'~')))
}

/// 形如 `Thu, 01 Jan 2026 10:11:12 GMT` 的真实日期，星期也要对得上。
fn is_http_date(text: &str) -> bool {
    const MONTHS: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
    let parse = || {
        let parts: Vec<_> = text.split([' ', ':']).collect();
        let [_, day, month, year, hour, minute, second, _] = parts[..] else { return None };
        let month = Month::January.nth_next(MONTHS.iter().position(|name| *name == month)? as u8);
        // 有的服务器用公元 1 年表示没有修改时间。
        let year = year.parse().ok().filter(|year| *year >= 100)?;
        let date = Date::from_calendar_date(year, month, day.parse().ok()?).ok()?;
        let time = Time::from_hms(hour.parse().ok()?, minute.parse().ok()?, second.parse().ok()?).ok()?;
        Some(PrimitiveDateTime::new(date, time))
    };
    // 与重新写出的文本逐字比较，分隔符、补零和星期都不会漏掉。
    let format =
        format_description!("[weekday repr:short], [day] [month repr:short] [year] [hour]:[minute]:[second] GMT");
    parse().and_then(|date| date.format(&format).ok()).is_some_and(|shown| shown == text)
}

/// 核对一个地址。`base` 是发出重定向的地址，此时只允许同源。
fn target(value: &str, base: Option<&Url>) -> Result<Url, Failure> {
    let unsafe_byte = |byte| matches!(byte, 0..=b' ' | 0x7f | b'\\' | b'#');
    if value.len() > 4096 || value.bytes().any(unsafe_byte) {
        return Err(Failure::Shown(INVALID_URL));
    }
    let same_origin = |url: &Url| base.is_none_or(|base| url.origin() == base.origin());
    let url = Url::options().base_url(base).parse(value).ok().filter(|url| {
        url.scheme() == "https"
            && url.port().is_none()
            && url.username().is_empty()
            && url.password().unwrap_or_default().is_empty()
            && same_origin(url)
    });
    let url = url.ok_or(Failure::Shown("仅支持无登录信息的 HTTPS 标准端口，且不允许跨站重定向。"))?;
    let address = match url.host() {
        Some(Host::Ipv4(ip)) => IpAddr::from(ip),
        Some(Host::Ipv6(ip)) => ip.into(),
        Some(Host::Domain(name)) if is_public_name(name) => return Ok(url),
        _ => return Err(Failure::Shown("请使用完整的公网主机名。")),
    };
    if is_public(address) { Ok(url) } else { Err(Failure::Shown("订阅地址不是公网地址。")) }
}

fn is_public_name(name: &str) -> bool {
    let is_label = |label: &str| {
        let edge = |byte: Option<&u8>| byte.is_some_and(u8::is_ascii_alphanumeric);
        let bytes = label.as_bytes();
        bytes.len() <= 63
            && edge(bytes.first())
            && edge(bytes.last())
            && bytes.iter().all(|byte| byte.is_ascii_alphanumeric() || *byte == b'-')
    };
    let local = [".localhost", ".local", ".internal", ".localdomain", ".home.arpa"];
    name.len() <= 253
        && name.contains('.')
        && name.split('.').all(is_label)
        && !local.iter().any(|suffix| name.ends_with(suffix))
}

/// 不带方括号的主机名或地址。
fn host(url: &Url) -> &str {
    url.host_str().expect("已核对过主机").trim_matches(['[', ']'])
}

/// 接通已经核对过的地址。
trait Connect {
    fn connect(
        &self,
        target: &Target,
        addresses: Addresses,
        deadline: Tick,
    ) -> impl Future<Output = Result<Option<TcpStream>>>;
}

/// 产品使用的唯一实现，不经过任何代理。
struct System;

/// 已经核对过的解析结果。拨号只能使用它，不会再次解析。
struct Resolved(Addresses);

impl Lookup for Resolved {
    async fn resolve(&self, _: &str, _: &Abort, _: Tick) -> Result<Addresses> {
        Ok(self.0.clone())
    }
}

impl Connect for System {
    async fn connect(&self, target: &Target, addresses: Addresses, deadline: Tick) -> Result<Option<TcpStream>> {
        let (resolver, signal) = (Resolved(addresses), Abort::new());
        let dial = Dial { target, timeout: DEADLINE, resolver: &resolver, avoid: None, signal: &signal };
        dial.open(deadline).await
    }
}

/// 下载使用的网络。
struct Network<C> {
    web: WebTls,
    resolver: Resolver,
    connect: C,
}

impl Network<System> {
    /// 只信任内置的公共根证书。
    fn new() -> Self {
        Self { web: WebTls::new(&Trust::bundled()), resolver: Resolver::new(Duration::ZERO), connect: System }
    }
}

impl<C: Connect> Network<C> {
    /// 处理一个请求，失败时返回可以显示的原因。
    async fn serve(&self, request: &Value) -> Result<Outcome, &'static str> {
        let proxy = match (request.get("port"), request.get("resolver")) {
            (None, None) => None,
            // 经代理下载要把主机名交给加密 DNS，两者须一并确认，缺一不可，也不能当作直连处理。
            (port, resolver) => {
                let port = port.and_then(Value::as_u64).and_then(|port| u16::try_from(port).ok());
                let confirmed = resolver.is_some_and(|resolver| resolver == "cloudflare");
                Some(port.filter(|port| *port > 0 && confirmed).ok_or("请先确认下载入口和加密 DNS。")?)
            }
        };
        let cached = |field: &str| request.get("cache").and_then(|cache| cache.get(field)).and_then(Value::as_str);
        let stored = Validators::new(cached("etag"), cached("lastModified"));
        let url = request.get("url").and_then(Value::as_str).ok_or(INVALID_URL)?;
        match with_deadline(DEADLINE, |deadline| self.download(url, proxy, &stored, deadline)).await {
            Some(Ok(outcome)) => Ok(outcome),
            Some(Err(Failure::Shown(message))) => Err(message),
            Some(Err(Failure::Other)) if proxy.is_none() => Err("下载失败，请检查网络和服务器证书。"),
            Some(Err(Failure::Other)) => Err("代理下载失败，请检查所选入口、加密 DNS 与证书。未改为直连。"),
            None => Err(TIMED_OUT),
        }
    }

    async fn download(
        &self,
        url: &str,
        proxy: Option<u16>,
        stored: &Validators,
        deadline: Tick,
    ) -> Result<Outcome, Failure> {
        let mut url = target(url, None)?;
        let mut hop = 0;
        loop {
            // 校验器属于用户确认的地址，不随重定向带走。
            let sent = if hop == 0 { stored.clone() } else { Validators::default() };
            let conditions = [("If-None-Match", &sent.etag), ("If-Modified-Since", &sent.last_modified)];
            let conditions = conditions.iter().filter_map(|(name, value)| Some((*name, value.as_deref()?)));
            let fields: Vec<_> = COMMON.into_iter().chain(conditions).collect();
            let stream = match proxy {
                Some(port) => self.proxied(port, host(&url), deadline).await?,
                None => self.direct(host(&url), deadline).await?,
            };
            let (head, mut connection) = self.request(stream, &url, &fields, deadline).await?;
            if matches!(head.status, 301 | 302 | 303 | 307 | 308) {
                let location = head.headers.get("location").filter(|text| hop < MAX_REDIRECTS && !text.is_empty());
                let location = location.ok_or(Failure::Shown("订阅重定向次数过多或目的地无效。"))?;
                // 字段值不一定是 UTF-8。逐字节对应为字符，非 ASCII 的部分由 URL 解析转义。
                url = target(&location.iter().map(|byte| char::from(*byte)).collect::<String>(), Some(&url))?;
                hop += 1;
                continue;
            }
            if head.status == 304 && sent != Validators::default() {
                return Ok(Outcome::NotModified(sent));
            }
            let data = receive(&mut connection, &head, FILE_LIMIT, FILE_TOO_BIG).await?;
            // 另一个地址的校验器不能留给原地址，服务器不允许保存的也不留。
            let keep = hop == 0 && is_storable(&head.headers);
            let field = |name| head.headers.get(name).filter(|_| keep).and_then(|value| str::from_utf8(value).ok());
            return Ok(Outcome::File { data, cache: Validators::new(field("etag"), field("last-modified")) });
        }
    }

    /// 加密 DNS 和订阅源都不能因上一阶段刚好就绪而在到期后发起下一阶段。
    async fn request(
        &self,
        stream: TcpStream,
        url: &Url,
        fields: &[(&str, &str)],
        deadline: Tick,
    ) -> Result<(ResponseHead, Connection), Failure> {
        check_deadline(deadline)?;
        let connection = Connection::open(&self.web, stream, host(url)).await?;
        check_deadline(deadline)?;
        Ok(connection.get(url, fields, HEAD_LIMIT).await?)
    }

    /// 直接连接。核对的与实际拨号的是同一次解析的结果。
    async fn direct(&self, host: &str, deadline: Tick) -> Result<TcpStream, Failure> {
        let addresses = match literal(host) {
            Some(address) => vec![address],
            None => {
                // 不按本机的地址族删减结果，否则会漏掉其中的内网地址。
                check_deadline(deadline)?;
                let found = self.resolver.lookup(host, false, &Abort::new(), Some(deadline)).await?;
                if !found.iter().all(|address| is_public(address.ip())) {
                    return Err(Failure::Shown(NOT_PUBLIC));
                }
                found
            }
        };
        check_deadline(deadline)?;
        self.connect.connect(&Target::new(host, 443), addresses, deadline).await?.ok_or(Failure::Shown(TIMED_OUT))
    }

    /// 经 `port` 上的代理连接。CONNECT 里只有核对过的地址，代理没有机会再次解析域名。
    async fn proxied(&self, port: u16, host: &str, deadline: Tick) -> Result<TcpStream, Failure> {
        let address = match literal(host) {
            Some(_) => host.to_owned(),
            None => self.resolve(port, host, deadline).await?,
        };
        open_tunnel(port, &address, deadline).await
    }

    /// 经同一代理向加密 DNS 查询。问题只含主机名，重定向和其他非 200 的应答都当作失败。
    async fn resolve(&self, port: u16, host: &str, deadline: Tick) -> Result<String, Failure> {
        let mut found = None;
        for (name, code) in [("A", 1), ("AAAA", 28)] {
            let url = format!("https://{RESOLVER_NAME}/dns-query?name={host}&type={name}");
            let url = Url::parse(&url).expect("主机名已核对，只含字母、数字、连字符和点");
            let fields: Vec<_> = COMMON.into_iter().chain([("Accept", "application/dns-json")]).collect();
            let stream = open_tunnel(port, RESOLVER_ADDRESS, deadline).await?;
            let (head, mut connection) = self.request(stream, &url, &fields, deadline).await?;
            let body = receive(&mut connection, &head, ANSWER_LIMIT, ANSWER_TOO_BIG).await?;
            let body = serde_json::from_slice(&body).map_err(|_| Failure::Other)?;
            let addresses = answers(&body, host, code)?;
            found = found.or(addresses.into_iter().next());
        }
        found.ok_or(Failure::Shown("加密 DNS 没有返回可用的订阅地址。"))
    }
}

fn check_deadline(deadline: Tick) -> Result<(), Failure> {
    if Tick::now() >= deadline { Err(Failure::Shown(TIMED_OUT)) } else { Ok(()) }
}

async fn open_tunnel(port: u16, address: &str, deadline: Tick) -> Result<TcpStream, Failure> {
    match tunnel::connect(port, &Target::new(address, 443), deadline).await? {
        tunnel::Open::Connected(stream) => Ok(stream),
        tunnel::Open::Refused => Err(Failure::Shown("所选代理未能建立 HTTPS 隧道，未改为直连。")),
        tunnel::Open::TimedOut => Err(Failure::Shown(TIMED_OUT)),
    }
}

/// 应答中 `code` 类型的地址。只要有一条不是公网地址，整个应答都不使用。
fn answers(body: &Value, host: &str, code: u8) -> Result<Vec<String>, Failure> {
    let question = body["Question"].as_array().filter(|questions| questions.len() == 1).map(|questions| &questions[0]);
    let asked = question.is_some_and(|question| {
        let name = question["name"].as_str().unwrap_or_default().to_ascii_lowercase();
        question["type"] == code && name.strip_suffix('.').unwrap_or(&name) == host
    });
    let complete = body["Status"] == 0 && matches!(body["TC"], Value::Null | Value::Bool(false));
    if !asked || !complete {
        return Err(Failure::Shown("加密 DNS 应答与问题不符。"));
    }
    let answers = match &body["Answer"] {
        Value::Null => &[][..],
        Value::Array(answers) if answers.iter().all(Value::is_object) => answers,
        _ => return Err(Failure::Other),
    };
    // 其余类型是解析途中的别名。
    let addresses = answers.iter().filter(|answer| answer["type"] == 1 || answer["type"] == 28);
    let checked = addresses.map(|answer| {
        let text = answer["data"].as_str().filter(|text| !text.contains('%') && text.contains(':') == (code == 28));
        let ip = text.and_then(parse_ip).filter(|ip| answer["type"] == code && is_public(*ip));
        ip.and(text).map(str::to_owned).ok_or(Failure::Shown(NOT_PUBLIC))
    });
    checked.collect()
}

/// 收全一份没有压缩的完整文件。声明的长度和实际收到的都不能超过 `limit`。
async fn receive(
    connection: &mut Connection,
    head: &ResponseHead,
    limit: usize,
    too_big: &'static str,
) -> Result<Vec<u8>, Failure> {
    if head.status != 200 || head.headers.all("content-range").any(|range| !range.is_empty()) {
        return Err(Failure::Shown("服务器没有返回完整文件。"));
    }
    if head.headers.all("content-encoding").any(|coding| !matches!(coding, b"" | b"identity")) {
        return Err(Failure::Shown("服务器应直接返回原始文件。"));
    }
    if matches!(head.framing, Framing::Length(length) if length > limit as u64) {
        return Err(Failure::Shown(too_big));
    }
    let mut size = 0;
    let admit = |part: usize| {
        size += part;
        if size > limit { Err(Failure::Shown(too_big)) } else { Ok(()) }
    };
    let body = connection.body(head, admit).await?;
    if body.is_empty() { Err(Failure::Shown("响应为空或下载不完整。")) } else { Ok(body) }
}

/// 服务器是否允许保存这份应答的校验器。
fn is_storable(headers: &Headers) -> bool {
    const NO_STORE: &[u8] = b"no-store";
    let word = |byte: Option<&u8>| byte.is_some_and(|byte| byte.is_ascii_alphanumeric() || *byte == b'_');
    // 有的服务器用分号代替逗号，按独立的词查找才不会漏掉。
    let forbidden = headers.all("cache-control").any(|value| {
        value.windows(NO_STORE.len()).enumerate().any(|(at, text)| {
            let (before, after) = (value[..at].last(), value.get(at + NO_STORE.len()));
            text.eq_ignore_ascii_case(NO_STORE) && !word(before) && !word(after)
        })
    });
    !forbidden && !headers.has_token("vary", "*")
}

/// `wataru-core subscription download`：处理标准输入里的一个下载请求。
pub fn main() -> ! {
    let result = read_request().and_then(|request| {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build();
        runtime.map_err(|_| "下载失败，请检查网络和服务器证书。")?.block_on(Network::new().serve(&request))
    });
    let reply = match result {
        Ok(Outcome::File { data, cache }) => json!({ "data": STANDARD.encode(data), "cache": cache }),
        Ok(Outcome::NotModified(cache)) => json!({ "notModified": true, "cache": cache }),
        Err(message) => json!({ "error": message }),
    };
    let mut output = io::stdout();
    let _ = output.write_all(reply.to_string().as_bytes()).and_then(|()| output.flush());
    process::exit(0)
}

#[cfg(test)]
mod tests;

fn read_request() -> Result<Value, &'static str> {
    const INVALID: &str = "订阅请求无效。";
    let mut input = Vec::new();
    io::stdin().take(REQUEST_LIMIT + 1).read_to_end(&mut input).map_err(|_| INVALID)?;
    if input.len() as u64 > REQUEST_LIMIT {
        return Err("订阅地址过长。");
    }
    serde_json::from_slice(&input).ok().filter(|request: &Value| !request.is_null()).ok_or(INVALID)
}
