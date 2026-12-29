//! 转发时重新生成报文头。

use crate::{
    body::BodyWriter,
    head::{Framing, RequestHead, ResponseHead, Version},
    headers::{Headers, items, write_field, write_fields},
};
use bytes::BytesMut;
use std::{cmp::Ordering, fmt::Write, time::SystemTime};
use time::{OffsetDateTime, macros::format_description};
use wataru_base::{Fault, Result};

/// 收到 `Expect: 100-continue` 后的临时响应。
pub const CONTINUE: &[u8] = b"HTTP/1.1 100 Continue\r\n\r\n";
/// CONNECT 建链成功的应答，其后就是隧道数据。
pub const ESTABLISHED: &[u8] = b"HTTP/1.1 200 Connection Established\r\n\r\n";

/// 入口自己的错误应答：没有正文，写出后关闭连接。只有 400、403、417、502、504。
pub fn error_response(status: u16) -> &'static [u8] {
    macro_rules! reply {
        ($line:literal) => {
            concat!("HTTP/1.1 ", $line, "\r\nConnection: close\r\nContent-Length: 0\r\n\r\n").as_bytes()
        };
    }
    match status {
        400 => reply!("400 Bad Request"),
        403 => reply!("403 Forbidden"),
        417 => reply!("417 Expectation Failed"),
        502 => reply!("502 Bad Gateway"),
        504 => reply!("504 Gateway Timeout"),
        _ => unreachable!("入口不会自行应答 {status}"),
    }
}

/// 写出发给源站的请求头，连接只用于这一次请求。
///
/// 请求目标保持原样。`host` 替换客户端的 Host，须是由目标地址规范化得到的 `主机[:端口]`。
pub fn request_out(head: &RequestHead, host: &str, out: &mut BytesMut) -> BodyWriter {
    for part in [&head.method, " ", &head.target, " HTTP/1.1\r\nHost: ", host, "\r\n"] {
        out.extend_from_slice(part.as_bytes());
    }
    write_fields(forwarded(&head.headers).filter(|(name, _)| !name.eq_ignore_ascii_case(b"host")), out);
    match head.framing {
        Framing::Length(length) => write_length(length, out),
        Framing::Chunked => write_chunked(&head.headers, out),
        // 这些方法通常没有正文。其余方法不写长度时，有的源站会回 411。
        _ if matches!(&head.method[..], "GET" | "HEAD" | "DELETE" | "OPTIONS" | "TRACE") => {}
        _ => write_length(0, out),
    }
    out.extend_from_slice(b"Connection: close\r\n\r\n");
    BodyWriter { chunked: head.framing == Framing::Chunked }
}

/// 写出发给客户端的响应头。第二项表示响应结束后是否保持连接；为 `false` 时必须关闭，正文可能靠它定界。
/// HTTP/1.0 客户端无法接收剩余的传输编码，此时返回错误且不写入任何内容。
pub fn response_out(head: &ResponseHead, request: &RequestHead, out: &mut BytesMut) -> Result<(BodyWriter, bool)> {
    // HTTP/1.0 客户端不认识分块，没有长度时只能靠关闭定界。
    let modern = request.version == Version::Http11;
    if !modern
        && head.framing != Framing::None
        && head.headers.transfer_codings().any(|coding| !coding.eq_ignore_ascii_case(b"chunked"))
    {
        return Err(Fault::plain("无法向 HTTP/1.0 客户端转发尚未解码的传输编码"));
    }
    let chunked = modern && matches!(head.framing, Framing::Chunked | Framing::Close);
    let length = match head.framing {
        Framing::None | Framing::Length(_) => head.headers.get("content-length"),
        Framing::Chunked | Framing::Close => None,
    };
    let keep = request.keep_alive && (modern || length.is_some());

    write!(out, "HTTP/1.1 {} ", head.status).expect("内存写入不会失败");
    out.extend_from_slice(&head.reason);
    out.extend_from_slice(b"\r\n");
    let mut dated = false;
    write_fields(forwarded(&head.headers).inspect(|(name, _)| dated |= name.eq_ignore_ascii_case(b"date")), out);
    if !dated {
        write_field(b"Date", http_date(SystemTime::now()).as_bytes(), out);
    }
    if let Some(length) = length {
        write_field(b"Content-Length", length, out);
    }
    // HEAD 响应没有正文，但仍说明 GET 会得到什么。204 和 304 不带传输编码，免得客户端去等正文。
    let described = request.method == "HEAD"
        && !matches!(head.status, 204 | 304)
        && head.headers.get("transfer-encoding").is_some();
    if chunked || modern && described {
        write_chunked(&head.headers, out);
    }
    write_field(b"Connection", if keep { b"keep-alive" } else { b"close" }, out);
    out.extend_from_slice(b"\r\n");
    Ok((BodyWriter { chunked }, keep))
}

/// 可以转发的字段：去掉逐跳字段、代理认证和 `Connection` 点名的字段。
///
/// 分帧字段不在其中，由编码器按实际写法重新生成，`Connection` 点名它们也不起作用。
fn forwarded(headers: &Headers) -> impl Iterator<Item = (&[u8], &[u8])> {
    const LOCAL: [&[u8]; 10] = [
        b"connection",
        b"proxy-connection",
        b"keep-alive",
        b"te",
        b"upgrade",
        b"proxy-authenticate",
        b"proxy-authorization",
        b"transfer-encoding",
        b"trailer",
        b"content-length",
    ];
    // 名单和字段都由对端决定长短，逐一比较会变成平方级开销，因此排序后二分查找。
    let mut named: Vec<_> = headers.all("connection").flat_map(items).collect();
    named.sort_unstable_by(|a, b| by_name(a, b));
    headers.iter().filter(move |(name, _)| {
        !LOCAL.iter().any(|local| name.eq_ignore_ascii_case(local))
            && named.binary_search_by(|item| by_name(item, name)).is_err()
    })
}

/// 字段名忽略大小写的顺序。
fn by_name(a: &[u8], b: &[u8]) -> Ordering {
    a.iter().map(u8::to_ascii_lowercase).cmp(b.iter().map(u8::to_ascii_lowercase))
}

fn write_length(length: u64, out: &mut BytesMut) {
    write_field(b"Content-Length", length.to_string().as_bytes(), out);
}

/// 声明分块写法和尾部字段。入口只解开分块这一层，其余传输编码仍在正文里，声明要保留。
fn write_chunked(headers: &Headers, out: &mut BytesMut) {
    let mut codings: Vec<_> = headers.transfer_codings().collect();
    while codings.pop_if(|last| last.eq_ignore_ascii_case(b"chunked")).is_some() {}
    codings.push(b"chunked");
    write_field(b"Transfer-Encoding", &codings.join(&b", "[..]), out);
    write_fields(headers.iter().filter(|(name, _)| name.eq_ignore_ascii_case(b"trailer")), out);
}

/// RFC 9110 的 IMF-fixdate。
fn http_date(at: SystemTime) -> String {
    let format =
        format_description!("[weekday repr:short], [day] [month repr:short] [year] [hour]:[minute]:[second] GMT");
    OffsetDateTime::from(at).format(&format).expect("固定格式可以表示系统时间")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn dates_use_the_fixed_length_format() {
        let at = SystemTime::UNIX_EPOCH + Duration::from_secs(784_111_777);
        assert_eq!(http_date(at), "Sun, 06 Nov 1994 08:49:37 GMT");
    }
}
