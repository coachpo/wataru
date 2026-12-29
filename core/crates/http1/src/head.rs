//! 报文头的增量解析，以及由它决定的正文定界。

use crate::{
    headers::{Headers, codings, items},
    invalid,
    scan::{Scan, fits, is_authority, is_text, is_token, line_end},
    truncated,
};
use bytes::{Buf, Bytes, BytesMut};
use std::{fmt, mem};
use wataru_base::{Fault, Result};

/// 报文版本。响应写成 0.9 或 2.0 时按 `Http10` 处理。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Version {
    Http10,
    Http11,
}

/// 正文在哪里结束。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Framing {
    /// 没有正文。
    None,
    Length(u64),
    Chunked,
    /// 直到连接关闭，只出现在响应中。
    Close,
}

/// 请求的期望。只有 HTTP/1.1 的普通请求才会有。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Expect {
    None,
    /// 应当先回 `100 Continue`，再等正文。
    Continue,
    /// 应当回 417。
    Unsupported,
}

/// 一条请求的报文头。
#[derive(Clone)]
pub struct RequestHead {
    pub method: String,
    /// 收到的请求目标原文，只含可见 ASCII。
    pub target: String,
    pub version: Version,
    pub headers: Headers,
    /// CONNECT 恒为 `None`：报文头之后都是隧道数据。
    pub framing: Framing,
    /// 客户端是否愿意在响应之后继续使用连接。为 `false` 时，这条请求之后的数据不再解析。
    pub keep_alive: bool,
    pub expect: Expect,
    /// HTTP/1.1 普通请求缺少 Host，应当回 400。
    pub missing_host: bool,
}

/// 不显示请求目标：其中可能有用户名、密码或签名参数。
impl fmt::Debug for RequestHead {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RequestHead")
            .field("method", &self.method)
            .field("version", &self.version)
            .field("headers", &self.headers)
            .field("framing", &self.framing)
            .finish_non_exhaustive()
    }
}

/// 一份最终响应的报文头。
#[derive(Clone, Debug)]
pub struct ResponseHead {
    pub version: Version,
    pub status: u16,
    /// 状态短语原文，可能为空。
    pub reason: Bytes,
    pub headers: Headers,
    /// HEAD 响应、204 和 304 恒为 `None`，`headers` 里仍可能有长度。
    pub framing: Framing,
}

/// 逐条解析同一连接上的报文头。
///
/// 两次调用之间，调用方只能在 `input` 末尾追加数据。返回错误后连接上的报文边界已不可信，不能继续使用。
pub struct HeadReader {
    scan: Scan,
    started: bool,
    stage: Stage,
    method: String,
    target: String,
    version: Version,
    status: u16,
    reason: Bytes,
}

#[derive(Clone, Copy)]
enum Stage {
    Method,
    Target,
    Version,
    Status,
    Reason,
    Fields,
}

impl HeadReader {
    /// `limit` 限制请求目标（或状态短语）、全部字段名和字段值的累计字节数，达到即报 `HPE_HEADER_OVERFLOW`，
    /// 不等报文头收全；此时含空白和换行的原始字节另限 64 KiB。`None` 表示不限，用于源站响应。
    pub fn new(limit: Option<usize>) -> Self {
        Self {
            scan: Scan::new(limit),
            started: false,
            stage: Stage::Method,
            method: String::new(),
            target: String::new(),
            version: Version::Http11,
            status: 0,
            reason: Bytes::new(),
        }
    }

    /// 解析下一条请求头，`None` 表示还需要输入。只取走报文头，其后的字节留在 `input` 中。
    /// 方法可以是任意 token，含义由调用方判断。
    pub fn request(&mut self, input: &mut BytesMut) -> Result<Option<RequestHead>> {
        let Some(headers) = self.read(input, Stage::Method)? else { return Ok(None) };
        let (method, target, version) = (mem::take(&mut self.method), mem::take(&mut self.target), self.version);
        let connect = method == "CONNECT";
        let framing = match declared(&headers, true)? {
            _ if connect => Framing::None,
            None => Framing::None,
            // 服务端读不到“连接关闭”这个边界：客户端还在等响应。
            Some(Framing::Close) => {
                return Err(invalid("HPE_INVALID_TRANSFER_ENCODING", "Request has invalid `Transfer-Encoding`"));
            }
            Some(framing) => framing,
        };
        let modern = version == Version::Http11 && !connect;
        Ok(Some(RequestHead {
            framing,
            keep_alive: keep_alive(version, &headers),
            expect: if modern { expectation(&headers) } else { Expect::None },
            missing_host: modern && headers.get("host").is_none(),
            method,
            target,
            version,
            headers,
        }))
    }

    /// 解析对 `method` 请求的最终响应头，`None` 表示还需要输入。
    ///
    /// 临时响应（100–199）直接丢弃。101 报错：转发的请求不带 Upgrade，源站无权切换协议。
    pub fn response(&mut self, input: &mut BytesMut, method: &str) -> Result<Option<ResponseHead>> {
        loop {
            let Some(headers) = self.read(input, Stage::Status)? else { return Ok(None) };
            let (version, status, reason) = (self.version, self.status, mem::take(&mut self.reason));
            let declared = declared(&headers, false)?;
            let framing = match status {
                101 => return Err(invalid("HPE_PAUSED_UPGRADE", "Pause on CONNECT/Upgrade")),
                100..200 => continue,
                204 | 304 => Framing::None,
                _ if method == "HEAD" => Framing::None,
                _ => declared.unwrap_or(Framing::Close),
            };
            return Ok(Some(ResponseHead { version, status, reason, headers, framing }));
        }
    }

    /// 是否已经收到当前报文头的首个字节。报文之间的空行不算。
    pub fn started(&self) -> bool {
        self.started
    }

    /// 对端不再发送。报文头只收到一部分时报错。
    pub fn finish(&self) -> Result<()> {
        if self.started { Err(truncated()) } else { Ok(()) }
    }

    /// 推进到报文头收全，返回字段并为下一份报文头复位。
    fn read(&mut self, input: &mut BytesMut, first: Stage) -> Result<Option<Headers>> {
        if !self.started {
            let blank = input.iter().take_while(|byte| matches!(byte, b'\r' | b'\n')).count();
            input.advance(blank);
            if input.is_empty() {
                return Ok(None);
            }
            self.started = true;
            self.stage = first;
        }
        let window = self.scan.window(input);
        if !(self.start_line(window)? && self.scan.fields(window)?) {
            self.scan.wait(window)?;
            return Ok(None);
        }
        self.started = false;
        Ok(Some(self.scan.finish(input)))
    }

    /// 推进起始行。返回 `true` 时已经到达字段区。
    fn start_line(&mut self, input: &[u8]) -> Result<bool> {
        let scan = &mut self.scan;
        loop {
            match self.stage {
                Stage::Method => {
                    let Some(byte) = scan.skip(input, is_token) else { return Ok(false) };
                    if byte != b' ' || scan.pos == 0 {
                        return Err(invalid("HPE_INVALID_METHOD", "Invalid method encountered"));
                    }
                    self.method = ascii(&input[..scan.pos]);
                    self.stage = Stage::Target;
                }
                Stage::Target => {
                    // 请求目标前后都允许有多个空格。起点仍为 0，说明还没遇到它的首字节。
                    if scan.mark == 0 {
                        if scan.skip(input, is_space).is_none() {
                            return Ok(false);
                        }
                        scan.mark = scan.pos;
                    }
                    let Some(byte) = scan.take(input, |byte| byte.is_ascii_graphic())? else { return Ok(false) };
                    let target = &input[scan.mark..scan.pos];
                    if byte != b' ' || !is_target(&self.method, target) {
                        return Err(invalid("HPE_INVALID_URL", "Invalid characters in url"));
                    }
                    self.target = ascii(target);
                    self.stage = Stage::Version;
                }
                Stage::Version => {
                    if scan.skip(input, is_space).is_none() {
                        return Ok(false);
                    }
                    let text = &input[scan.pos..];
                    let bad = |at| if at < 9 { bad_version(at) } else { invalid("HPE_STRICT", "Expected LF after CR") };
                    if !fits(b"HTTP/#.#\r\n", text).map_err(bad)? {
                        return Ok(false);
                    }
                    self.version = match &text[5..8] {
                        b"1.1" => Version::Http11,
                        b"1.0" => Version::Http10,
                        _ => return Err(bad_version(5)),
                    };
                    scan.pos += 10;
                    self.stage = Stage::Fields;
                }
                Stage::Status => {
                    let bad = |at| if at < 9 { bad_version(at) } else { bad_status() };
                    if !fits(b"HTTP/#.# ###", input).map_err(bad)? {
                        return Ok(false);
                    }
                    self.version = match &input[5..8] {
                        b"1.1" => Version::Http11,
                        // 有的源站在 HTTP/1 连接上写 2.0。转发时版本号会重写，这里只求能读。
                        b"1.0" | b"0.9" | b"2.0" => Version::Http10,
                        _ => return Err(bad_version(5)),
                    };
                    self.status = input[9..12].iter().fold(0, |status, digit| status * 10 + u16::from(digit - b'0'));
                    if self.status < 100 {
                        return Err(bad_status());
                    }
                    scan.pos = 12;
                    self.stage = Stage::Reason;
                }
                Stage::Reason => {
                    // 没有短语时，状态码后面的空格也可以省略。
                    if scan.mark == 0 {
                        match input.get(scan.pos) {
                            Some(b' ') => scan.pos += 1,
                            Some(b'\r') => {}
                            Some(_) => return Err(bad_status()),
                            None => return Ok(false),
                        }
                        scan.mark = scan.pos;
                    }
                    if scan.take(input, |byte| !matches!(byte, b'\r' | b'\n'))?.is_none() {
                        return Ok(false);
                    }
                    if !line_end(&input[scan.pos..])? {
                        return Ok(false);
                    }
                    let reason = &input[scan.mark..scan.pos];
                    // 含控制字符的短语不转发，当作没有。
                    if reason.iter().all(|byte| is_text(*byte)) {
                        self.reason = Bytes::copy_from_slice(reason);
                    }
                    scan.pos += 2;
                    self.stage = Stage::Fields;
                }
                Stage::Fields => return Ok(true),
            }
        }
    }
}

/// `at` 是起始行版本部分出错的位置。
fn bad_version(at: usize) -> Fault {
    if at < 5 {
        invalid("HPE_INVALID_CONSTANT", "Expected HTTP/")
    } else {
        invalid("HPE_INVALID_VERSION", "Invalid HTTP version")
    }
}

fn bad_status() -> Fault {
    invalid("HPE_INVALID_STATUS", "Invalid status code")
}

fn is_space(byte: u8) -> bool {
    byte == b' '
}

fn ascii(bytes: &[u8]) -> String {
    String::from_utf8(bytes.to_vec()).expect("已检查为 ASCII")
}

/// 绝对地址必须写全 `方案://主机`，主机部分只能用 RFC 3986 允许的字符。
///
/// 目标会原样转发。宽松的 URL 解析器会把 `http:h`、`http://a\b` 修正成合法地址，源站却可能按原文理解，
/// 于是请求发往一台主机，内容却指向另一台。
fn is_target(method: &str, target: &[u8]) -> bool {
    let authority = if method == "CONNECT" {
        target
    } else if matches!(target.first(), Some(b'/' | b'*')) {
        return true;
    } else {
        let scheme = target.iter().take_while(|byte| byte.is_ascii_alphabetic()).count();
        match target[scheme..].strip_prefix(b"://") {
            Some(rest) if scheme > 0 => rest,
            _ => return false,
        }
    };
    let end = authority.iter().position(|byte| matches!(byte, b'/' | b'?')).unwrap_or(authority.len());
    let authority = &authority[..end];
    authority.iter().all(|byte| is_authority(*byte)) && !authority.windows(2).any(|pair| pair == b"@@")
}

/// 报文头声明的正文定界，没有声明时为 `None`。`Framing::Close` 表示有传输编码，但最后一项不是 chunked。
///
/// 重复或互相矛盾的声明会让前后两跳读出不同的边界，两个方向都拒绝，不替发送方挑一个。
fn declared(headers: &Headers, request: bool) -> Result<Option<Framing>> {
    let mut found = None;
    for (name, value) in headers.iter() {
        if name.eq_ignore_ascii_case(b"content-length") {
            found = match found {
                None => Some(Framing::Length(length(value)?)),
                Some(Framing::Length(_)) => {
                    return Err(invalid("HPE_UNEXPECTED_CONTENT_LENGTH", "Duplicate Content-Length"));
                }
                Some(_) => {
                    let reason = "Content-Length can't be present with Transfer-Encoding";
                    return Err(invalid("HPE_INVALID_CONTENT_LENGTH", reason));
                }
            };
        } else if name.eq_ignore_ascii_case(b"transfer-encoding") {
            let bad = |reason| Err(invalid("HPE_INVALID_TRANSFER_ENCODING", reason));
            if matches!(found, Some(Framing::Length(_))) {
                return bad("Transfer-Encoding can't be present with Content-Length");
            }
            if value.is_empty() {
                return bad("Empty Transfer-Encoding");
            }
            let mut list = codings(value);
            for coding in &mut list {
                // 请求里 chunked 只能出现一次，并且在最后。源站重复声明的情况则实际存在，只解一层。
                if request && found == Some(Framing::Chunked) {
                    return bad("Invalid `Transfer-Encoding` header value");
                }
                found = Some(match coding {
                    // 列表里的空项不算编码，`chunked,` 的最后一项仍是 chunked。
                    b"" => found.unwrap_or(Framing::Close),
                    _ if coding.eq_ignore_ascii_case(b"chunked") => Framing::Chunked,
                    _ => Framing::Close,
                });
            }
            if list.quoted {
                return bad("Unterminated quoted string in Transfer-Encoding");
            }
        }
    }
    Ok(found)
}

/// 只接受十进制数字：`+5`、`5,5` 这类写法各家解释不同。
fn length(value: &[u8]) -> Result<u64> {
    let digits = std::str::from_utf8(value).ok().filter(|text| text.bytes().all(|byte| byte.is_ascii_digit()));
    digits
        .and_then(|text| text.parse().ok())
        .ok_or_else(|| invalid("HPE_INVALID_CONTENT_LENGTH", "Invalid Content-Length"))
}

/// `Proxy-Connection` 不是标准字段，但有些客户端只对代理发送它，两者同等对待。
///
/// `close` 优先，后面漏写逗号也算：多关一次连接无害，漏掉它会让客户端一直等到超时。
fn keep_alive(version: Version, headers: &Headers) -> bool {
    let mut keep = version == Version::Http11;
    for item in headers.all("connection").chain(headers.all("proxy-connection")).flat_map(items) {
        let first = item.split(u8::is_ascii_whitespace).next();
        if first.is_some_and(|word| word.eq_ignore_ascii_case(b"close")) {
            return false;
        }
        keep |= item.eq_ignore_ascii_case(b"keep-alive");
    }
    keep
}

/// 只要出现独立的 `100-continue` 一词就算，容忍附带的参数和其他期望。
fn expectation(headers: &Headers) -> Expect {
    const CONTINUE: &[u8] = b"100-continue";
    let word = |byte: Option<&u8>| byte.is_some_and(|byte| byte.is_ascii_alphanumeric() || *byte == b'_');
    let mut expect = Expect::None;
    for value in headers.all("expect") {
        let found = value.windows(CONTINUE.len()).enumerate().any(|(at, text)| {
            let (before, after) = (value[..at].last(), value.get(at + CONTINUE.len()));
            text.eq_ignore_ascii_case(CONTINUE) && !word(before) && !word(after)
        });
        if found {
            return Expect::Continue;
        }
        expect = Expect::Unsupported;
    }
    expect
}
