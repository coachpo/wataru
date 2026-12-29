//! 随机报文上的性质。种子固定，失败可以重现。

use crate::support::{LIMIT, Random, every_split, read_requests, read_response, text};
use bytes::BytesMut;
use serde_json::{Value, json};
use std::time::Duration;
use wataru_base::clock::Tick;
use wataru_http1::{
    Body, BodyReader, BodyWriter, Framing, HeadReader, Headers, RequestHead, Version, request_out, response_out,
};

/// 按语法拼出的报文，以及读它的一方应当得到的内容。
struct Sample {
    wire: Vec<u8>,
    /// 全部字段，按写出的顺序。
    fields: Vec<(String, String)>,
    /// 其中应当转发给下一跳的部分，不含分帧字段。
    kept: Vec<(String, String)>,
    body: Vec<u8>,
    trailers: Vec<(String, String)>,
    /// 没有长度也没有分块，只能读到连接关闭。
    open: bool,
}

struct Request {
    method: &'static str,
    target: String,
    version: &'static str,
    message: Sample,
}

const VALUES: [&str; 9] = ["", "1", "a, b", "a b", "\"q; =\"", "x\ty", "\u{e4}\u{b8}\u{ad}", "close", "chunked"];

fn field(random: &mut Random, name: &str, value: &str, wire: &mut Vec<u8>) {
    let before = random.pick(&["", " ", " ", " ", "\t ", "  "]);
    let after = random.pick(&["", "", "", " ", " \t"]);
    wire.extend(format!("{name}:{before}{value}{after}\r\n").chars().map(|char| char as u8));
}

fn body(random: &mut Random) -> Vec<u8> {
    let scale = 1 << random.below(10);
    let size = random.below(scale);
    (0..size).map(|_| random.pick(b"abc0\r\n:; \x00\xff")).collect()
}

fn chunks(random: &mut Random, mut body: &[u8], trailers: &[(String, String)], wire: &mut Vec<u8>) {
    let extension = |random: &mut Random| random.pick(&["", "", "", ";a", ";a=b;c=\"d \\\" e\"", ";;x"]);
    while !body.is_empty() {
        let (chunk, rest) = body.split_at(1 + random.below(body.len()));
        let zeros = "0".repeat(random.below(3));
        let size = if random.below(2) == 0 { format!("{:x}", chunk.len()) } else { format!("{:X}", chunk.len()) };
        wire.extend(format!("{zeros}{size}{}\r\n", extension(random)).bytes());
        wire.extend(chunk);
        wire.extend(b"\r\n");
        body = rest;
    }
    wire.extend(format!("0{}\r\n", extension(random)).bytes());
    for (name, value) in trailers {
        field(random, name, value, wire);
    }
    wire.extend(b"\r\n");
}

/// `bodiless` 表示这份报文声明分帧但没有正文，例如 HEAD 响应。
fn sample(random: &mut Random, start: String, response: bool, bodiless: bool) -> Sample {
    let mut fields = Vec::new();
    let mut kept = Vec::new();
    for index in 0..random.below(6) {
        let entry = (format!("X-{index}"), random.pick(&VALUES).to_owned());
        fields.push(entry.clone());
        kept.push(entry);
    }
    for name in ["Keep-Alive", "TE", "Upgrade", "Proxy-Authorization", "Proxy-Authenticate", "Proxy-Connection"] {
        if random.below(8) == 0 {
            fields.insert(random.below(fields.len() + 1), (name.to_owned(), "x-value".to_owned()));
        }
    }
    if random.below(4) == 0 {
        fields.insert(random.below(fields.len() + 1), ("x-hop".to_owned(), "1".to_owned()));
        // 点名分帧字段不起作用。
        let named = random.pick(&["X-Hop", "foo, X-HOP , bar", "content-length, x-hop, transfer-encoding, trailer"]);
        fields.push(("Connection".to_owned(), named.to_owned()));
    }
    if !response {
        fields.insert(random.below(fields.len() + 1), ("Host".to_owned(), "client.test".to_owned()));
    }

    let mut data = body(random);
    let mut trailers = Vec::new();
    let mut open = false;
    let declared = match response {
        true => random.pick(&["close", "length", "chunked", "chunked", "gzip"]),
        false => random.pick(&["none", "length", "chunked", "chunked"]),
    };
    match declared {
        "length" => fields.push(("content-length".to_owned(), data.len().to_string())),
        "chunked" => {
            let codings = random.pick(&["chunked", "Chunked", "gzip, chunked"]);
            fields.push(("Transfer-Encoding".to_owned(), codings.to_owned()));
            for index in 0..random.below(3) {
                trailers.push((format!("X-End-{index}"), random.pick(&VALUES).to_owned()));
            }
        }
        "gzip" => {
            fields.push(("Transfer-Encoding".to_owned(), "gzip".to_owned()));
            open = true;
        }
        _ => open = response,
    }
    let empty = bodiless || declared == "none";
    if empty {
        data.clear();
        trailers.clear();
    }

    let mut wire = start.into_bytes();
    for (name, value) in &fields {
        field(random, name, value, &mut wire);
    }
    wire.extend(b"\r\n");
    if !empty {
        if declared == "chunked" { chunks(random, &data, &trailers, &mut wire) } else { wire.extend(&data) }
    }
    Sample { wire, fields, kept, body: data, trailers, open: open && !empty }
}

fn request(random: &mut Random) -> Request {
    let method = random.pick(&["GET", "HEAD", "POST", "PUT", "DELETE", "OPTIONS", "PROPFIND", "X-CUSTOM"]);
    let target = format!("http://h.test:{}/{}", 1 + random.below(9999), random.pick(&["", "a?b=c#d", "//", "%2F\"<>"]));
    let version = random.pick(&["1.1", "1.1", "1.0"]);
    let message = sample(random, format!("{method} {target} HTTP/{version}\r\n"), false, false);
    Request { method, target, version, message }
}

fn pairs(entries: &[(String, String)]) -> Value {
    entries.iter().map(|(name, value)| json!([name, value])).collect()
}

#[test]
fn pipelined_requests_are_read_back_exactly() {
    let mut random = Random(11);
    for _ in 0..400 {
        let samples: Vec<_> = (0..1 + random.below(4)).map(|_| request(&mut random)).collect();
        // HTTP/1.0 请求没有要求保持连接，其后的数据不属于这条连接。
        let read = samples.iter().position(|sample| sample.version == "1.0").map_or(samples.len(), |last| last + 1);
        let wire: Vec<u8> = samples.iter().flat_map(|sample| sample.message.wire.clone()).collect();
        let rest: Vec<u8> = samples[read..].iter().flat_map(|sample| sample.message.wire.clone()).collect();
        let found = every_split(&wire, read_requests);
        let expected: Value = samples[..read]
            .iter()
            .map(|sample| {
                json!({
                    "method": sample.method, "target": sample.target, "version": sample.version,
                    "headers": pairs(&sample.message.fields), "keep_alive": sample.version == "1.1",
                    "body": text(&sample.message.body), "trailers": pairs(&sample.message.trailers),
                })
            })
            .collect();
        assert_eq!(found, json!({ "messages": expected, "rest": text(&rest) }));
    }
}

fn copy(framing: Framing, writer: BodyWriter, input: &mut BytesMut, out: &mut BytesMut) {
    let mut reader = BodyReader::new(framing, None);
    loop {
        let item = reader.next(input).unwrap();
        match item.unwrap_or_else(|| reader.finish().unwrap()) {
            Body::Data(data) => writer.data(&data, out),
            Body::End(trailers) => return writer.end(&trailers, out),
        }
    }
}

/// 读出一份正文。`closed` 表示对端随后关闭。
fn drain(framing: Framing, input: &mut BytesMut, closed: bool) -> (Vec<u8>, Headers) {
    let mut reader = BodyReader::new(framing, None);
    let mut body = Vec::new();
    loop {
        match reader.next(input).unwrap() {
            Some(Body::Data(data)) => body.extend_from_slice(&data),
            Some(Body::End(trailers)) => return (body, trailers),
            None => {
                assert!(closed, "保持连接的报文必须自带边界");
                let Body::End(trailers) = reader.finish().unwrap() else { unreachable!() };
                return (body, trailers);
            }
        }
    }
}

/// 除去编码器自己写的字段。
fn forwarded(headers: &Headers) -> Value {
    let own = ["host", "content-length", "transfer-encoding", "trailer", "connection", "date"];
    let foreign = headers.iter().filter(|(name, _)| !own.contains(&&text(name).to_ascii_lowercase()[..]));
    foreign.map(|(name, value)| json!([text(name), text(value)])).collect()
}

#[test]
fn reencoded_requests_carry_the_same_message() {
    let mut random = Random(12);
    for _ in 0..3_000 {
        let Request { method, target, message, .. } = request(&mut random);
        let mut input = BytesMut::from(&message.wire[..]);
        let head = HeadReader::new(LIMIT).request(&mut input).unwrap().unwrap();
        let mut out = BytesMut::new();
        let writer = request_out(&head, "origin.test:81", &mut out);
        copy(head.framing, writer, &mut input, &mut out);
        assert!(input.is_empty());

        let wire = text(&out);
        let received = HeadReader::new(LIMIT).request(&mut out).unwrap().unwrap();
        assert_eq!((&received.method[..], &received.target), (method, &target));
        assert_eq!(received.headers.all("host").collect::<Vec<_>>(), [b"origin.test:81"]);
        assert_eq!(received.headers.all("connection").collect::<Vec<_>>(), [b"close"]);
        assert_eq!(forwarded(&received.headers), pairs(&message.kept), "{wire:?}");
        let (body, trailers) = drain(received.framing, &mut out, false);
        assert_eq!((text(&body), forwarded(&trailers)), (text(&message.body), pairs(&message.trailers)), "{wire:?}");
        assert!(out.is_empty(), "{wire:?}");
    }
}

#[test]
fn reencoded_responses_carry_the_same_message_to_every_client() {
    const NEXT: &[u8] = b"HTTP/1.1 204 Next\r\n\r\n";
    let mut random = Random(13);
    for _ in 0..4_000 {
        let method = random.pick(&["GET", "GET", "HEAD"]);
        let status = random.pick(&[200, 200, 200, 404, 204, 304]);
        let bodiless = method == "HEAD" || matches!(status, 204 | 304);
        let start = format!("HTTP/1.{} {status} Why\r\n", random.below(2));
        let sample = sample(&mut random, start, true, bodiless);
        let mut input = BytesMut::from(&sample.wire[..]);
        let head = HeadReader::new(None).response(&mut input, method).unwrap().unwrap();
        assert_eq!(head.framing == Framing::Close, sample.open);

        let old = random.below(3) == 0;
        let connection = random.pick(&["", "Connection: close\r\n", "Connection: keep-alive\r\n"]);
        let mut request = client(method, old, connection);
        let mut out = BytesMut::new();
        let gzip = !bodiless && head.headers.has_token("transfer-encoding", "gzip");
        if old && gzip {
            assert!(response_out(&head, &request, &mut out).is_err());
            assert!(out.is_empty(), "拒绝转发时不能写出源站状态行");
            // 同一份样本给 HTTP/1.1 客户端，仍须逐字节核对正文与尾部。
            request = client(method, false, connection);
        }
        let old = request.version == Version::Http10;
        let (writer, keep) = response_out(&head, &request, &mut out).unwrap();
        copy(head.framing, writer, &mut input, &mut out);
        assert!(input.is_empty());
        assert!(request.keep_alive || !keep);
        assert!(old || request.keep_alive == keep, "HTTP/1.1 客户端总能靠长度或分块保持连接");

        let wire = text(&out);
        if keep {
            out.extend_from_slice(NEXT);
        }
        let mut heads = HeadReader::new(None);
        let received = heads.response(&mut out, method).unwrap().unwrap();
        assert_eq!((received.status, &received.reason[..]), (status, &b"Why"[..]));
        assert_eq!(received.headers.has_token("connection", "keep-alive"), keep);
        assert_eq!(received.headers.has_token("connection", "close"), !keep);
        assert_eq!(received.headers.all("date").count(), 1);
        assert!(!old || received.headers.get("transfer-encoding").is_none(), "{wire:?}");
        if gzip {
            assert_eq!(received.headers.get("transfer-encoding"), Some(&b"gzip, chunked"[..]));
        }
        assert_eq!(forwarded(&received.headers), pairs(&sample.kept), "{wire:?}");
        let (body, trailers) = drain(received.framing, &mut out, !keep);
        let expected = if received.framing == Framing::Chunked { pairs(&sample.trailers) } else { json!([]) };
        assert_eq!((text(&body), forwarded(&trailers)), (text(&sample.body), expected), "{wire:?}");
        if keep {
            assert_eq!(heads.response(&mut out, "GET").unwrap().unwrap().status, 204, "{wire:?}");
        }
        assert!(out.is_empty(), "{wire:?}");
    }
}

fn client(method: &str, old: bool, connection: &str) -> RequestHead {
    let version = if old { "1.0" } else { "1.1" };
    let wire = format!("{method} http://h.test/ HTTP/{version}\r\nHost: h\r\n{connection}\r\n");
    let head = HeadReader::new(LIMIT).request(&mut BytesMut::from(wire.as_bytes())).unwrap().unwrap();
    assert_eq!(head.version == Version::Http10, old);
    head
}

/// 在结构字符附近增删改，尽量落在合法与非法的边界上。
fn mutate(random: &mut Random, wire: &mut Vec<u8>) {
    let noise = b"\r\n :\t,;\"\\0a=@/\x00\x7f\xff";
    let near: Vec<_> = (0..wire.len()).filter(|at| b"\r\n :,;=\"".contains(&wire[*at])).collect();
    let at = if near.is_empty() { random.below(wire.len() + 1) } else { random.pick(&near) + random.below(2) };
    match random.below(7) {
        0 | 1 => wire.insert(at, random.pick(noise)),
        2 | 3 if at < wire.len() => drop(wire.remove(at)),
        4 if at < wire.len() => wire[at] = random.pick(noise),
        5 => wire.truncate(at),
        _ => {
            let end = (at + random.below(12)).min(wire.len());
            let copied = wire[at..end].to_vec();
            wire.splice(at..at, copied);
        }
    }
}

#[test]
fn damaged_messages_are_judged_by_content_alone() {
    let mut random = Random(14);
    let mut accepted = 0;
    for _ in 0..6_000 {
        let response = random.below(3) == 0;
        let mut wire = if response {
            let status = random.pick(&["200 OK", "204 ", "304", "103 Early"]);
            sample(&mut random, format!("HTTP/1.1 {status}\r\n"), true, false).wire
        } else {
            request(&mut random).message.wire
        };
        for _ in 0..1 + random.below(3) {
            mutate(&mut random, &mut wire);
        }
        if response {
            every_split(&wire, |parts| read_response(parts, "GET", None));
            continue;
        }
        every_split(&wire, read_requests);
        accepted += usize::from(agrees_with_httparse(&wire));
    }
    assert!(accepted > 500, "变异后仍应有足够多的合法报文头：{accepted}");
}

/// 凡是这里接受的请求头，另一个解析器也必须接受，并读出相同的内容和长度。返回是否接受。
fn agrees_with_httparse(wire: &[u8]) -> bool {
    let mut input = BytesMut::from(wire);
    let Ok(Some(head)) = HeadReader::new(LIMIT).request(&mut input) else { return false };
    let start = wire.iter().position(|byte| !matches!(byte, b'\r' | b'\n')).unwrap();
    let mut fields = [httparse::EMPTY_HEADER; 64];
    let mut other = httparse::Request::new(&mut fields);
    let mut config = httparse::ParserConfig::default();
    config.allow_multiple_spaces_in_request_line_delimiters(true);
    let size = config.parse_request(&mut other, &wire[start..]).unwrap().unwrap();
    assert_eq!(start + size, wire.len() - input.len(), "{:?}", text(wire));
    assert_eq!((other.method, other.path), (Some(&head.method[..]), Some(&head.target[..])));
    assert_eq!(other.version, Some(u8::from(head.version == Version::Http11)));
    let seen: Vec<_> = other.headers.iter().map(|header| (header.name.as_bytes(), header.value)).collect();
    assert_eq!(seen, head.headers.iter().collect::<Vec<_>>());
    true
}

/// 逐字节到达时，每个字节也只检查一次。从头重扫的实现要处理数百亿字节，远远超出时限。
#[test]
fn byte_by_byte_input_costs_linear_work() {
    const SIZE: usize = 256 * 1024;
    let started = Tick::now();
    let in_time = || assert!(started.elapsed() < Duration::from_secs(20), "耗时没有随长度线性增长");

    let mut heads = HeadReader::new(None);
    let mut input = BytesMut::from(&b"HTTP/1.1 200 OK\r\nX-Large: "[..]);
    for _ in 0..SIZE {
        input.extend_from_slice(b"a");
        assert!(heads.response(&mut input, "GET").unwrap().is_none());
        in_time();
    }
    input.extend_from_slice(b"\r\nTransfer-Encoding: chunked\r\n\r\n");
    let head = heads.response(&mut input, "GET").unwrap().unwrap();
    assert_eq!(head.headers.get("x-large").map(<[u8]>::len), Some(SIZE));

    let mut body = BodyReader::new(head.framing, None);
    for _ in 0..SIZE {
        input.extend_from_slice(b"0");
        assert_eq!(body.next(&mut input).unwrap(), None);
        assert!(input.is_empty(), "块大小行不能在缓冲中累积");
    }
    input.extend_from_slice(b"\r\nX-End: ");
    for _ in 0..SIZE {
        input.extend_from_slice(b"b");
        assert_eq!(body.next(&mut input).unwrap(), None);
        in_time();
    }
    input.extend_from_slice(b"\r\n\r\n");
    let Some(Body::End(trailers)) = body.next(&mut input).unwrap() else { panic!("尾部已收全") };
    assert_eq!(trailers.get("x-end").map(<[u8]>::len), Some(SIZE));
}
