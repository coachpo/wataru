//! 夹具中的期望值由独立实现录制：解析用 llhttp 9.5.0 的严格模式，转发用基于 Node.js 26.15.1 http 模块的代理。
//! 带 `differs` 的条目是有意不同的地方，期望值按这里的约定写，并说明理由。

use crate::support::{LIMIT, bytes, every_split, read_requests, read_response, text};
use bytes::BytesMut;
use serde_json::{Map, Value, json};
use wataru_http1::{Body, BodyReader, BodyWriter, Framing, HeadReader, request_out, response_out};

#[test]
fn messages_parse_as_recorded() {
    for vector in load(include_str!("../vectors/parse.json")) {
        let found = match vector.get("request") {
            Some(input) => every_split(&raw(input), read_requests),
            None => {
                let method = vector["method"].as_str().unwrap();
                every_split(&raw(&vector["response"]), |parts| read_response(parts, method, None))
            }
        };
        assert_eq!(found, expand(&vector["expect"]), "{}", vector["id"]);
    }
}

/// 在报文的每一处结构位置逐一放入 256 个字节，接受的集合必须与录制的完全相同。
#[test]
fn every_byte_is_allowed_only_where_recorded() {
    for vector in load(include_str!("../vectors/bytes.json")) {
        let request = vector.get("request");
        let around = request.unwrap_or(&vector["response"]);
        let (before, after) = (raw(&around[0]), raw(&around[1]));
        let accepted = |byte: &u8| {
            let wire = [&before[..], &[*byte], &after].concat();
            if request.is_some() {
                read_requests(&[&wire])["messages"].get(0).is_some()
            } else {
                read_response(&[&wire], "GET", None)["response"]["complete"] == true
            }
        };
        let allowed: Vec<_> = (0..=255).filter(accepted).collect();
        assert_eq!(text(&allowed), vector["allowed"], "{}", vector["id"]);
    }
}

/// 两条分帧字段的每一种先后组合。行是第一条，列是第二条，末列没有第二条。
///
/// 前后两跳对边界的理解只要有一种组合不同，就可能把一条报文的正文当成下一条报文。
#[test]
fn framing_declarations_combine_as_recorded() {
    let table: Value = serde_json::from_str(include_str!("../vectors/framing.json")).unwrap();
    for direction in ["request", "response"] {
        let lines = table[direction]["lines"].as_array().unwrap();
        let mut lines: Vec<_> = lines.iter().map(|line| format!("{}\r\n", line.as_str().unwrap())).collect();
        lines.push(String::new());
        for (first, recorded) in lines.iter().zip(table[direction]["verdicts"].as_array().unwrap()) {
            let found: String =
                lines.iter().map(|second| verdict(direction, &format!("{first}{second}\r\n"))).collect();
            assert_eq!(found, recorded.as_str().unwrap(), "{direction} {first}");
        }
    }
}

/// `x` 拒绝，`n` 没有正文，`l` 按长度，`c` 分块，`e` 读到关闭。
fn verdict(direction: &str, fields: &str) -> char {
    let framing = if direction == "request" {
        let mut input = BytesMut::from(format!("POST / HTTP/1.1\r\n{fields}").as_bytes());
        HeadReader::new(LIMIT).request(&mut input).map(|head| head.unwrap().framing)
    } else {
        let mut input = BytesMut::from(format!("HTTP/1.1 200 OK\r\n{fields}").as_bytes());
        HeadReader::new(None).response(&mut input, "GET").map(|head| head.unwrap().framing)
    };
    match framing {
        Err(_) => 'x',
        Ok(Framing::None | Framing::Length(0)) => 'n',
        Ok(Framing::Length(_)) => 'l',
        Ok(Framing::Chunked) => 'c',
        Ok(Framing::Close) => 'e',
    }
}

#[test]
fn messages_are_forwarded_as_recorded() {
    for vector in load(include_str!("../vectors/forward.json")) {
        let id = &vector["id"];
        let mut input = BytesMut::from(&raw(&vector["request"])[..]);
        let head = HeadReader::new(LIMIT).request(&mut input).unwrap().unwrap();
        let mut sent = BytesMut::new();
        let writer = request_out(&head, vector["host"].as_str().unwrap(), &mut sent);
        copy(head.framing, writer, &mut input, &mut sent);
        assert_eq!(view_request(&sent), vector["sent"], "{id}");

        let mut input = BytesMut::from(&raw(&vector["response"])[..]);
        let response = HeadReader::new(None).response(&mut input, &head.method).unwrap().unwrap();
        let mut received = BytesMut::new();
        let (writer, keep) = response_out(&response, &head, &mut received).unwrap();
        copy(response.framing, writer, &mut input, &mut received);
        let mut view = view_response(&received, &head.method);
        // 源站没有给出日期时由编码器补上当前时间，夹具中写作 `*`。
        if vector["received"]["headers"]["date"] == "*" {
            assert!(
                view["headers"]["date"].as_str().is_some_and(|date| date.len() == 29 && date.ends_with(" GMT")),
                "{id}"
            );
            view["headers"]["date"] = json!("*");
        }
        assert_eq!(view, vector["received"], "{id}");
        assert_eq!(json!(keep), vector["keep"], "{id}");
    }
}

fn copy(framing: Framing, writer: BodyWriter, input: &mut BytesMut, out: &mut BytesMut) {
    let mut reader = BodyReader::new(framing, LIMIT);
    loop {
        let item = reader.next(input).unwrap();
        match item.unwrap_or_else(|| reader.finish().unwrap()) {
            Body::Data(data) => writer.data(&data, out),
            Body::End(trailers) => return writer.end(&trailers, out),
        }
    }
}

fn load(json: &str) -> Vec<Value> {
    serde_json::from_str(json).unwrap()
}

/// 长文本写成数组，其中 `[文本, 次数]` 表示重复。
fn raw(input: &Value) -> Vec<u8> {
    bytes(expand(input).as_str().unwrap())
}

fn expand(value: &Value) -> Value {
    let piece = |part: &Value| match part {
        Value::String(text) => Some(text.clone()),
        Value::Array(pair) if pair.len() == 2 => Some(pair[0].as_str()?.repeat(pair[1].as_u64()? as usize)),
        _ => None,
    };
    match value {
        Value::Array(parts) if parts.iter().any(|part| part.get(1).is_some_and(Value::is_u64)) => {
            json!(parts.iter().map(|part| piece(part).unwrap()).collect::<String>())
        }
        Value::Array(parts) => parts.iter().map(expand).collect(),
        Value::Object(entries) => entries.iter().map(|(key, value)| (key.clone(), expand(value))).collect(),
        other => other.clone(),
    }
}

fn view_request(wire: &[u8]) -> Value {
    let mut fields = [httparse::EMPTY_HEADER; 64];
    let mut head = httparse::Request::new(&mut fields);
    let size = head.parse(wire).unwrap().unwrap();
    let line = format!("{} {} HTTP/1.{}", head.method.unwrap(), head.path.unwrap(), head.version.unwrap());
    let mut view = view(head.headers, &wire[size..], false);
    view["line"] = json!(line);
    view
}

fn view_response(wire: &[u8], method: &str) -> Value {
    let mut fields = [httparse::EMPTY_HEADER; 64];
    let mut head = httparse::Response::new(&mut fields);
    let size = head.parse(wire).unwrap().unwrap();
    assert_eq!(head.version, Some(1));
    let status = head.code.unwrap();
    let bodiless = method == "HEAD" || matches!(status, 204 | 304);
    let mut view = view(head.headers, &wire[size..], bodiless);
    view["status"] = json!(status);
    view
}

/// 独立读出一份报文的内容。没有长度也没有分块时，其余字节都是正文。
fn view(headers: &[httparse::Header<'_>], rest: &[u8], bodiless: bool) -> Value {
    let headers = merge(headers);
    let declared = |name: &str| headers.get(name).and_then(Value::as_str);
    let mut trailers = Map::new();
    let body = if bodiless {
        assert!(rest.is_empty());
        Vec::new()
    } else if declared("transfer-encoding").is_some_and(|codings| codings.ends_with("chunked")) {
        let mut body = Vec::new();
        let mut rest = rest;
        loop {
            let end = rest.windows(2).position(|pair| pair == b"\r\n").unwrap();
            let size = usize::from_str_radix(std::str::from_utf8(&rest[..end]).unwrap(), 16).unwrap();
            rest = &rest[end + 2..];
            if size == 0 {
                break;
            }
            body.extend_from_slice(&rest[..size]);
            assert_eq!(&rest[size..size + 2], b"\r\n");
            rest = &rest[size + 2..];
        }
        let mut fields = [httparse::EMPTY_HEADER; 16];
        let (size, fields) = httparse::parse_headers(rest, &mut fields).unwrap().unwrap();
        assert_eq!(size, rest.len());
        trailers = merge(fields);
        body
    } else {
        if let Some(length) = declared("content-length") {
            assert_eq!(rest.len(), length.parse::<usize>().unwrap());
        }
        rest.to_vec()
    };
    let mut view = json!({ "headers": headers, "body": text(&body) });
    if !trailers.is_empty() {
        view["trailers"] = Value::Object(trailers);
    }
    view
}

/// 录制方会合并重复字段并统一小写，比较时照做。
fn merge(headers: &[httparse::Header<'_>]) -> Map<String, Value> {
    const FIRST: [&str; 4] = ["authorization", "content-length", "content-type", "location"];
    let mut merged: Map<String, Value> = Map::new();
    for header in headers {
        let name = header.name.to_ascii_lowercase();
        let value = text(header.value);
        let joined = match merged.get(&name).and_then(Value::as_str) {
            None => value,
            Some(first) if FIRST.contains(&&name[..]) => first.to_owned(),
            Some(earlier) => {
                let glue = match &name[..] {
                    "cookie" => "; ",
                    "set-cookie" => "\n",
                    _ => ", ",
                };
                format!("{earlier}{glue}{value}")
            }
        };
        merged.insert(name, json!(joined));
    }
    merged
}
