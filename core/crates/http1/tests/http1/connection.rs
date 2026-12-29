//! 一条连接上的典型过程，以及调用方依赖的边界。

use crate::support::{LIMIT, every_split, read_requests, read_response, text};
use bytes::BytesMut;
use serde_json::json;
use wataru_http1::{
    Body, BodyReader, CONTINUE, ESTABLISHED, Framing, HeadReader, Headers, Version, error_response, request_out,
    response_out,
};

const GET: &[u8] = b"GET http://h.test/ HTTP/1.1\r\nHost: h.test\r\n\r\n";

fn head(reader: &mut HeadReader, input: &mut BytesMut) -> wataru_http1::RequestHead {
    reader.request(input).unwrap().expect("请求头已收全")
}

#[test]
fn requests_on_one_connection_do_not_leak_into_each_other() {
    let mut input = BytesMut::from(
        &b"GET http://a.test/first HTTP/1.1\r\nHost: a.test\r\n\r\n\
        POST http://b.test/private HTTP/1.1\r\nHost: b.test\r\nAuthorization: Bearer only-for-B\r\nContent-Length: 15\r\n\r\nbody-only-for-B\
        GET http://a.test/third HTTP/1.1\r\nHost: a.test\r\n\r\n"[..],
    );
    let mut heads = HeadReader::new(LIMIT);
    let sent = ["a.test", "b.test", "a.test"].map(|host| {
        let head = head(&mut heads, &mut input);
        let mut out = BytesMut::new();
        let writer = request_out(&head, host, &mut out);
        let mut body = BodyReader::new(head.framing, LIMIT);
        while let Body::Data(data) = body.next(&mut input).unwrap().unwrap() {
            writer.data(&data, &mut out);
        }
        writer.end(&Headers::default(), &mut out);
        text(&out)
    });
    assert_eq!(sent[0], "GET http://a.test/first HTTP/1.1\r\nHost: a.test\r\nConnection: close\r\n\r\n");
    assert_eq!(
        sent[1],
        "POST http://b.test/private HTTP/1.1\r\nHost: b.test\r\nAuthorization: Bearer only-for-B\r\n\
        Content-Length: 15\r\nConnection: close\r\n\r\nbody-only-for-B"
    );
    assert_eq!(sent[2], "GET http://a.test/third HTTP/1.1\r\nHost: a.test\r\nConnection: close\r\n\r\n");
    assert!(input.is_empty());
}

#[test]
fn an_upload_can_be_drained_after_an_early_response() {
    let mut input = BytesMut::from(&b"POST http://h.test/ HTTP/1.1\r\nHost: h\r\nContent-Length: 524288\r\n\r\nx"[..]);
    let mut heads = HeadReader::new(LIMIT);
    let request = head(&mut heads, &mut input);
    let mut body = BodyReader::new(request.framing, LIMIT);
    let mut early = BytesMut::from(&b"HTTP/1.1 413 Too Large\r\nConnection: close\r\nContent-Length: 0\r\n\r\n"[..]);
    let response = HeadReader::new(None).response(&mut early, "POST").unwrap().unwrap();
    let (_, keep) = response_out(&response, &request, &mut BytesMut::new()).unwrap();
    assert!(keep, "剩余上传仍有边界，连接可以继续使用");

    let mut left = 524_288;
    for part in vec![b'x'; 524_287].chunks(60_000).chain([GET]) {
        input.extend_from_slice(part);
        while left > 0 {
            let Some(Body::Data(data)) = body.next(&mut input).unwrap() else { break };
            left -= data.len();
        }
    }
    assert_eq!(body.next(&mut input).unwrap(), Some(Body::End(Headers::default())));
    assert_eq!(head(&mut heads, &mut input).method, "GET");
    assert!(input.is_empty());
}

#[test]
fn an_oversized_head_fails_at_the_byte_that_reaches_the_limit() {
    // 地址 14，Host 10，字段名 7，其余是 X-Large 的值。
    let start = b"GET http://h.test/ HTTP/1.1\r\nHost: h.test\r\nX-Large: ";
    let allowed = 16 * 1024 - 14 - 10 - 7 - 1;
    let mut input = BytesMut::from(&start[..]);
    let mut heads = HeadReader::new(LIMIT);
    for _ in 0..allowed {
        input.extend_from_slice(b"x");
        assert!(heads.request(&mut input).unwrap().is_none());
    }
    input.extend_from_slice(b"x");
    let fault = heads.request(&mut input).unwrap_err();
    assert_eq!((fault.code(), &fault.to_string()[..]), ("HPE_HEADER_OVERFLOW", "Parse Error: Header overflow"));

    let mut whole = [&start[..], &[b'x'; 17_000], b"\r\n\r\n"].concat();
    let expected = json!({ "messages": [], "error": "HPE_HEADER_OVERFLOW" });
    assert_eq!(read_requests(&[&whole]), expected);
    assert_eq!(read_requests(&[&whole[..8000], &whole[8000..]]), expected);
    whole.truncate(whole.len() - 4);
    assert_eq!(read_requests(&[&whole]), expected, "没有结束空行也立即拒绝");
}

#[test]
fn a_body_in_the_same_write_does_not_count_against_the_head() {
    let body = "body-data-".repeat(8_000);
    let message = format!("POST http://h.test/ HTTP/1.1\r\nHost: h\r\nContent-Length: {}\r\n\r\n{body}", body.len());
    let found = every_split(message.as_bytes(), read_requests);
    assert_eq!(found["messages"][0]["body"], body);
    assert_eq!(found["rest"], "");
}

#[test]
fn thousands_of_fields_and_large_cookies_survive_forwarding() {
    let many: String = (0..2_100).map(|index| format!("x{index}: x\r\n")).collect();
    let cookie = format!("session={}", "x".repeat(20 * 1024));
    let mut input = BytesMut::from(
        &format!("GET http://h.test/ HTTP/1.1\r\nHost: h\r\n{many}X-Request-Tail: preserved\r\n\r\n").into_bytes()[..],
    );
    let request = head(&mut HeadReader::new(LIMIT), &mut input);
    let mut sent = BytesMut::new();
    let _ = request_out(&request, "h.test", &mut sent);
    let sent = text(&sent);
    assert!(sent.contains(&many) && sent.contains("\r\nX-Request-Tail: preserved\r\n"));

    let mut input = BytesMut::from(
        &format!(
            "HTTP/1.1 200 OK\r\n{many}Set-Cookie: {cookie}\r\nX-Response-Tail: preserved\r\nContent-Length: 0\r\n\r\n"
        )
        .into_bytes()[..],
    );
    let response = HeadReader::new(None).response(&mut input, "GET").unwrap().unwrap();
    let mut received = BytesMut::new();
    let _ = response_out(&response, &request, &mut received).unwrap();
    let received = text(&received);
    assert!(received.contains(&many) && received.contains(&format!("\r\nSet-Cookie: {cookie}\r\n")));
    assert!(received.contains("\r\nX-Response-Tail: preserved\r\n"));

    // 计数不含分隔符和换行：4000 条短字段原始 24 KB，只计 8 KB。
    let short = format!("GET http://h.test/ HTTP/1.1\r\nHost: h\r\n{}\r\n", "a: b\r\n".repeat(4_000));
    let request = head(&mut HeadReader::new(LIMIT), &mut BytesMut::from(short.as_bytes()));
    assert_eq!(request.headers.all("A").count(), 4_000);
}

#[test]
fn connect_leaves_everything_after_the_head_untouched() {
    let mut input = BytesMut::from(GET);
    input.extend_from_slice(b"CONNECT h.test:443 HTTP/1.1\r\nHost: h.test:443\r\nContent-Length: 3\r\n\r\nfirst-");
    let mut heads = HeadReader::new(LIMIT);
    assert_eq!(head(&mut heads, &mut input).method, "GET");
    let connect = head(&mut heads, &mut input);
    assert_eq!((&connect.method[..], &connect.target[..], connect.framing), ("CONNECT", "h.test:443", Framing::None));
    assert!(!connect.missing_host);
    input.extend_from_slice(b"later\r\n\r\n");
    assert_eq!(&input[..], b"first-later\r\n\r\n");
}

#[test]
fn the_end_of_input_is_judged_by_what_is_outstanding() {
    let mut heads = HeadReader::new(LIMIT);
    let mut input = BytesMut::from(&b"\r\n\r\n"[..]);
    assert!(heads.request(&mut input).unwrap().is_none());
    assert!(!heads.started() && heads.finish().is_ok(), "空行不算开始");
    assert!(input.is_empty(), "空行不能在缓冲中累积");

    input.extend_from_slice(b"G");
    assert!(heads.request(&mut input).unwrap().is_none());
    assert!(heads.started());
    assert_eq!(heads.finish().unwrap_err().code(), "HPE_INVALID_EOF_STATE");

    input.extend_from_slice(&GET[1..]);
    assert_eq!(head(&mut heads, &mut input).framing, Framing::None);
    assert!(!heads.started() && heads.finish().is_ok());

    for framing in [Framing::Length(1), Framing::Chunked] {
        assert_eq!(BodyReader::new(framing, LIMIT).finish().unwrap_err().code(), "HPE_INVALID_EOF_STATE");
    }
    for framing in [Framing::None, Framing::Length(0), Framing::Close] {
        assert_eq!(BodyReader::new(framing, LIMIT).finish().unwrap(), Body::End(Headers::default()));
    }
}

#[test]
fn bytes_after_the_end_of_a_body_are_never_consumed() {
    for (framing, wire) in
        [(Framing::None, ""), (Framing::Length(2), "ok"), (Framing::Chunked, "2\r\nok\r\n0\r\nX-End: 1\r\n\r\n")]
    {
        let mut input = BytesMut::from(format!("{wire}GET /").as_bytes());
        let mut body = BodyReader::new(framing, LIMIT);
        while let Body::Data(_) = body.next(&mut input).unwrap().unwrap() {}
        assert_eq!(body.next(&mut input).unwrap(), Some(Body::End(Headers::default())));
        assert_eq!(&input[..], b"GET /", "{framing:?}");
    }
}

#[test]
fn an_old_client_must_be_closed_after_a_body_without_length() {
    let mut input = BytesMut::from(&b"GET http://h.test/ HTTP/1.0\r\nConnection: keep-alive\r\n\r\n"[..]);
    let request = head(&mut HeadReader::new(LIMIT), &mut input);
    let mut input = BytesMut::from(&b"HTTP/1.0 200 OK\r\n\r\nvalid-prefix"[..]);
    let response = HeadReader::new(None).response(&mut input, "GET").unwrap().unwrap();
    assert_eq!(response.framing, Framing::Close);
    let mut out = BytesMut::new();
    let (writer, keep) = response_out(&response, &request, &mut out).unwrap();
    assert!(!keep, "只有关闭才能表示结束，截断时调用方必须复位");
    let head = out.len();
    writer.data(&input, &mut out);
    writer.end(&Headers::default(), &mut out);
    assert_eq!(&out[head..], b"valid-prefix");
}

#[test]
fn quoted_transfer_parameters_are_not_separate_codings() {
    let coding = r#"example; key="a\",chunked,b\\", other; note="x,,y""#;
    let wire = format!("POST / HTTP/1.1\r\nHost: h\r\nTransfer-Encoding: {coding}, Chunked\r\n\r\n");
    let request = head(&mut HeadReader::new(LIMIT), &mut BytesMut::from(wire.as_bytes()));
    assert_eq!(request.framing, Framing::Chunked);
    let mut out = BytesMut::new();
    let _ = request_out(&request, "h", &mut out);
    let expected = format!("Transfer-Encoding: {coding}, chunked\r\n");
    assert_eq!(text(&out), format!("POST / HTTP/1.1\r\nHost: h\r\n{expected}Connection: close\r\n\r\n"));

    let wire = format!("HTTP/1.1 200 OK\r\nDate: now\r\nTransfer-Encoding: {coding}\r\n\r\n");
    let mut input = BytesMut::from(wire.as_bytes());
    let response = HeadReader::new(None).response(&mut input, "POST").unwrap().unwrap();
    assert_eq!(response.framing, Framing::Close);
    assert!(!response.headers.has_token("transfer-encoding", "chunked"));
    out.clear();
    let _ = response_out(&response, &request, &mut out).unwrap();
    assert_eq!(text(&out), format!("HTTP/1.1 200 OK\r\nDate: now\r\n{expected}Connection: keep-alive\r\n\r\n"));
}

#[test]
fn rebuilding_transfer_codings_preserves_quoted_bytes() {
    let coding = r#"example; key="a,b,,c\,d\"e""#;
    let fields = format!("Transfer-Encoding: {coding}\r\nTransfer-Encoding: Chunked\r\n");
    let wire = format!("HTTP/1.1 200 OK\r\nDate: now\r\n{fields}\r\n");
    let mut input = BytesMut::from(wire.as_bytes());
    let response = HeadReader::new(None).response(&mut input, "GET").unwrap().unwrap();
    assert_eq!(response.framing, Framing::Chunked);
    let request = head(&mut HeadReader::new(LIMIT), &mut BytesMut::from(GET));
    let mut out = BytesMut::new();
    let _ = response_out(&response, &request, &mut out).unwrap();
    let received = HeadReader::new(None).response(&mut out, "GET").unwrap().unwrap();
    assert_eq!(received.headers.get("transfer-encoding"), Some(format!("{coding}, chunked").as_bytes()));
}

#[test]
fn unterminated_transfer_parameters_cannot_hide_a_message_boundary() {
    for coding in [r#"example; p="a, chunked"#, r#"example; p="a\", chunked"#, r#"example; p="a\"#] {
        let fields = format!("Transfer-Encoding: {coding}\r\n\r\n");
        let request = format!("POST / HTTP/1.1\r\nHost: h\r\n{fields}");
        let response = format!("HTTP/1.1 200 OK\r\n{fields}");
        let error = "HPE_INVALID_TRANSFER_ENCODING";
        assert_eq!(every_split(request.as_bytes(), read_requests)["error"], error, "{coding}");
        assert_eq!(every_split(response.as_bytes(), |s| read_response(s, "GET", None))["error"], error, "{coding}");
    }
}

#[test]
fn an_empty_write_does_not_end_a_chunked_body() {
    let mut input = BytesMut::from(&b"HTTP/1.1 200 OK\r\n\r\n"[..]);
    let response = HeadReader::new(None).response(&mut input, "GET").unwrap().unwrap();
    let request = head(&mut HeadReader::new(LIMIT), &mut BytesMut::from(GET));
    let mut out = BytesMut::new();
    let (writer, keep) = response_out(&response, &request, &mut out).unwrap();
    assert!(keep, "HTTP/1.1 客户端改用分块，不必关闭");
    let head = out.len();
    writer.data(b"", &mut out);
    writer.data(b"0123456789abcdef", &mut out);
    let mut trailers = Headers::default();
    trailers.push("X-End", "1");
    writer.end(&trailers, &mut out);
    assert_eq!(&out[head..], b"10\r\n0123456789abcdef\r\n0\r\nX-End: 1\r\n\r\n");
}

#[test]
fn a_limited_response_reader_reports_oversized_heads() {
    let large =
        [&b"HTTP/1.1 200 OK\r\nX-Extra: "[..], &[b'a'; 16 * 1024 + 1], b"\r\nContent-Length: 2\r\n\r\nok"].concat();
    let limited = every_split(&large, |parts| read_response(parts, "GET", LIMIT));
    assert_eq!(limited, json!({ "error": "HPE_HEADER_OVERFLOW" }));
    assert_eq!(read_response(&[&large], "GET", None)["response"]["body"], "ok");

    let reason = [&b"HTTP/1.1 200 "[..], &[b'a'; 16 * 1024], b"\r\n\r\n"];
    assert_eq!(read_response(&reason, "GET", LIMIT), json!({ "error": "HPE_HEADER_OVERFLOW" }));

    let trailers =
        [&b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n0\r\nX-Extra: "[..], &[b'a'; 17_000], b"\r\n\r\n"];
    assert_eq!(read_response(&trailers, "GET", LIMIT)["error"], "HPE_HEADER_OVERFLOW");
    assert_eq!(read_response(&trailers, "GET", None)["response"]["complete"], true);
}

#[test]
fn a_response_of_any_other_version_is_treated_as_1_0() {
    for (version, expected) in
        [("1.1", Version::Http11), ("1.0", Version::Http10), ("0.9", Version::Http10), ("2.0", Version::Http10)]
    {
        let mut input = BytesMut::from(format!("HTTP/{version} 200 OK\r\n\r\n").as_bytes());
        let head = HeadReader::new(None).response(&mut input, "GET").unwrap().unwrap();
        assert_eq!(head.version, expected, "{version}");
    }
}

#[test]
fn fixed_replies_are_exact() {
    for (status, line) in [
        (400, "400 Bad Request"),
        (403, "403 Forbidden"),
        (417, "417 Expectation Failed"),
        (502, "502 Bad Gateway"),
        (504, "504 Gateway Timeout"),
    ] {
        let expected = format!("HTTP/1.1 {line}\r\nConnection: close\r\nContent-Length: 0\r\n\r\n");
        assert_eq!(error_response(status), expected.as_bytes());
    }
    assert_eq!(ESTABLISHED, b"HTTP/1.1 200 Connection Established\r\n\r\n");
    assert_eq!(CONTINUE, b"HTTP/1.1 100 Continue\r\n\r\n");
}

#[test]
fn body_bytes_are_shared_but_heads_are_not() {
    let mut input = BytesMut::with_capacity(64 * 1024);
    let capacity = input.capacity();
    input.extend_from_slice(
        b"POST http://h.test/ HTTP/1.1\r\nHost: h\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n",
    );
    let start = input.as_ptr();
    let position = input.windows(5).position(|part| part == b"hello").unwrap();
    let request = head(&mut HeadReader::new(LIMIT), &mut input);
    let mut body = BodyReader::new(request.framing, LIMIT);
    let Some(Body::Data(data)) = body.next(&mut input).unwrap() else { panic!("块数据已到达") };
    assert_eq!(data.as_ptr(), start.wrapping_add(position));
    drop(data);
    assert_eq!(body.next(&mut input).unwrap(), None);
    assert!(input.try_reclaim(capacity), "报文头在响应结束前一直保留，不能占住读取缓冲");
    assert_eq!(request.headers.get("host"), Some(&b"h"[..]));
}

#[test]
fn debug_output_names_fields_without_values() {
    let mut input = BytesMut::from(
        &b"POST http://user:secret@h.test/?key=secret HTTP/1.1\r\nHost: h\r\nCookie: secret\r\nContent-Length: 6\r\n\r\nsecret"[..],
    );
    let request = head(&mut HeadReader::new(LIMIT), &mut input);
    let body = BodyReader::new(request.framing, LIMIT).next(&mut input).unwrap();
    let shown = format!("{request:?} {body:?}");
    assert!(shown.contains("Cookie") && shown.contains("POST"), "{shown}");
    assert!(!shown.contains("secret"), "{shown}");
}
