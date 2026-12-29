//! HTTP 代理的异常路径：截断、取消、非法报文与无进展期限，以及每种情况下连接怎样结束。

#[path = "support/lab.rs"]
mod lab;
#[path = "support/http.rs"]
mod support;

use lab::*;
use std::time::Duration;
use support::*;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    time::Instant,
};
use wataru_base::Target;

const BAD: &str = "HTTP/1.1 400 Bad Request\r\nConnection: close\r\nContent-Length: 0\r\n\r\n";
/// 首部超过上限，而且一直没有结束的空行。
fn oversized() -> String {
    format!("GET http://h.test/ HTTP/1.1\r\nHost: h\r\nX-Large: {}", "x".repeat(17_000))
}

fn request(method: &str, path: &str, extra: &str) -> String {
    let host = host(path);
    format!("{method} http://{host}{path} HTTP/1.1\r\nHost: {host}\r\n{extra}\r\n")
}

fn get(path: &str) -> String {
    request("GET", path, "")
}

/// 出口接通 `path` 这条请求的目标后读完请求头。
async fn granted(gateway: &mut Gateway, path: &str) -> Session {
    let mut session = gateway.to(path).await;
    session.grant();
    session.until("\r\n\r\n").await;
    session
}

/// 无进展期限为 `stall` 的入口。
fn impatient(gateway: &Gateway, stall: Duration) -> TestEntry {
    TestEntry::with(gateway.address, TOKEN, None, LONG, stall)
}

/// 首条请求无法解析时，应用总能读到完整的 400，出口看不到任何连接。
#[tokio::test]
async fn unreadable_first_requests_get_a_plain_refusal() {
    let gateway = Gateway::start(LONG).await;
    for cut in CUTS {
        for (input, code) in [
            (oversized(), "HPE_HEADER_OVERFLOW"),
            ("GET http://h.test/ HTTP/1.1\r\nHost : h\r\n\r\n".into(), "HPE_INVALID_HEADER_TOKEN"),
            (
                request("POST", "/", "Content-Length: 1\r\nTransfer-Encoding: chunked\r\n"),
                "HPE_INVALID_TRANSFER_ENCODING",
            ),
            ("\u{16}\u{3}\u{1} ClientHello".into(), "HPE_INVALID_METHOD"),
        ] {
            let mut lab = patient(gateway.address);
            let mut app = App::with_cut(&lab, cut).await;
            app.send(input).await;
            let (reply, ended) = app.rest().await;
            assert_eq!((&text(&reply)[..], ended), (BAD, Ended::Fin), "{code}");
            app.released().await;
            let event = lab.event().await;
            assert_eq!(event["kind"], "client.rejected");
            assert_eq!((&event["stage"], &event["protocol"]), (&"LOCAL".into(), &"HTTP".into()));
            assert_eq!(event["code"], code);
        }
        // 请求头收到一半就结束。
        let mut lab = patient(gateway.address);
        let mut app = App::with_cut(&lab, cut).await;
        app.send("GET http://h.test/ HT").await;
        app.finish().await;
        let (reply, ended) = app.rest().await;
        assert_eq!((&text(&reply)[..], ended), (BAD, Ended::Fin));
        app.released().await;
        assert_eq!(lab.event().await["code"], "HPE_INVALID_EOF_STATE");
    }
    assert_eq!(gateway.connections(), 0);
}

/// 前一条响应没有写完时，后面的错误只能中断连接：任何字节都会被当成前一条响应的内容。
#[tokio::test]
async fn an_unreadable_follow_up_never_leaks_into_the_previous_response() {
    let mut gateway = Gateway::start(LONG).await;
    for cut in CUTS {
        for started in [false, true] {
            for (follow, code) in [
                (oversized(), "HPE_HEADER_OVERFLOW"),
                ("\0".into(), "HPE_INVALID_METHOD"),
                ("GET http://h.test/ HT".into(), "HPE_INVALID_EOF_STATE"),
            ] {
                let mut lab = patient(gateway.address);
                let mut app = App::with_cut(&lab, cut).await;
                app.send(get("/first")).await;
                let first = granted(&mut gateway, "/first").await;
                if started {
                    // 声明的长度恰好能装下整段 400。
                    first.send(format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\nprefix", 6 + BAD.len()));
                    app.until("\r\n\r\nprefix").await;
                }
                app.try_send(follow).await;
                if code == "HPE_INVALID_EOF_STATE" {
                    app.quiet().await;
                    app.finish().await;
                }
                app.ends(Ended::Reset).await;
                first.cancelled().await;
                app.released().await;
                let events = lab.events_until("tunnel.interrupted").await;
                assert_eq!(events.len(), 3);
                assert_eq!((&events[1]["kind"], &events[1]["code"]), (&"client.rejected".into(), &code.into()));
                assert_eq!(events[2]["code"], "ABORT_ERR");
            }
        }
    }
}

/// 上传中的语法错误和提前结束都不能被源站当成完整的请求。
#[tokio::test]
async fn a_broken_upload_is_never_completed() {
    let mut gateway = Gateway::start(LONG).await;
    let trailers = format!("4\r\nhalf\r\n0\r\nX-Large: {}", "x".repeat(17_000));
    for cut in CUTS {
        for (framing, body, code) in [
            ("Content-Length: 10\r\n", "half", None),
            ("Transfer-Encoding: chunked\r\n", "4\r\nhalf\r\n", None),
            ("Transfer-Encoding: chunked\r\n", "4\r\nhalf\r\nzz\r\n", Some("HPE_INVALID_CHUNK_SIZE")),
            ("Transfer-Encoding: chunked\r\n", "4\r\nhalfway", Some("HPE_STRICT")),
            (
                "Transfer-Encoding: chunked\r\n",
                "4\r\nhalf\r\n0\r\nContent-Length: 4\r\n\r\n",
                Some("HPE_INVALID_CONTENT_LENGTH"),
            ),
            ("Transfer-Encoding: chunked\r\n", &trailers, Some("HPE_HEADER_OVERFLOW")),
        ] {
            let mut lab = patient(gateway.address);
            let mut app = App::with_cut(&lab, cut).await;
            app.send(request("POST", "/", framing) + &body[..body.find("half").unwrap() + 4]).await;
            let mut session = granted(&mut gateway, "/").await;
            session.until("f").await;
            app.try_send(&body[body.find("half").unwrap() + 4..]).await;
            if code.is_none() {
                app.finish().await;
            }
            app.ends(Ended::Reset).await;
            session.cancelled().await;
            app.released().await;
            let events = lab.events_until("client.rejected").await;
            assert_eq!(events.last().unwrap()["code"], code.unwrap_or("HPE_INVALID_EOF_STATE"));
        }
    }
}

/// HTTP/1.0 客户端无法辨认分块之外的传输编码，不能去掉声明却把编码后的内容当作成功响应。
#[tokio::test]
async fn an_old_client_never_gets_a_body_with_undeclared_transfer_codings() {
    let lab = direct();
    let origin = Origin::start().await;
    for (coding, body) in [
        ("gzip", "encoded"),
        ("gzip, chunked", "7\r\nencoded\r\n0\r\n\r\n"),
        ("GZip\r\nTransfer-Encoding: , Chunked,", "7\r\nencoded\r\n0\r\n\r\n"),
    ] {
        let mut app = App::open(&lab).await;
        app.send(format!("GET {} HTTP/1.0\r\nConnection: keep-alive\r\n\r\n", origin.url("/"))).await;
        let (mut site, _) = origin.request().await;
        site.send(format!("HTTP/1.1 200 OK\r\nTransfer-Encoding: {coding}\r\n\r\n{body}")).await;
        drop(site);
        app.expect(&refusal("502 Bad Gateway")).await;
        app.ends(Ended::Fin).await;
        app.released().await;
    }
}

/// 源站没有给出完整的响应：没有任何内容时回 502，否则复位。FIN 会让应用把前缀当成全部。
#[tokio::test]
async fn truncated_responses_are_never_presented_as_complete() {
    let exit = TestExit::start(|_| {}).await;
    for cut in CUTS {
        for (version, response, prefix) in [
            ("1.1", "", None),
            ("1.1", "HTTP/1.1 200 OK\r\nContent-Le", None),
            ("1.1", "HTTP/1.1 200 OK\r\nContent-Length: 1, 2\r\n\r\n", None),
            ("1.1", "HTTP/1.1 100 Continue\r\n\r\n", None),
            ("1.1", "HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\nhalf", Some("half")),
            ("1.0", "HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\nhalf", Some("half")),
            ("1.0", "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n4\r\nhalf\r\n", Some("half")),
        ] {
            let mut lab = patient(exit.address);
            let origin = Origin::start().await;
            let mut app = App::with_cut(&lab, cut).await;
            app.send(format!("GET {} HTTP/{version}\r\nHost: h\r\n\r\n", origin.url("/"))).await;
            let mut site = origin.next_cut(cut).await;
            site.until("\r\n\r\n").await;
            site.send(response).await;
            // 源站正常结束连接，但响应并不完整。
            site.finish().await;
            match prefix {
                Some(prefix) => {
                    app.until("\r\n\r\n").await;
                    app.expect(prefix).await;
                    app.ends(Ended::Reset).await;
                }
                None => {
                    app.expect(&refusal("502 Bad Gateway")).await;
                    app.ends(Ended::Fin).await;
                }
            }
            app.released().await;
            let events = lab.events_until("tunnel.interrupted").await;
            assert_eq!(events[1]["code"], "ERR_INCOMPLETE_RESPONSE");
            assert_eq!((&events[1]["stage"], &events[1]["message"]), (&"RESPONSE".into(), &"响应中断".into()));
        }
    }
}

#[tokio::test]
async fn an_invalid_chunk_from_the_origin_resets_after_the_prefix() {
    let mut gateway = Gateway::start(LONG).await;
    for bad in ["zz\r\n", "4\r\nabcdefg", "0\r\nContent-Length: 3\r\n\r\n"] {
        let lab = patient(gateway.address);
        let mut app = App::open(&lab).await;
        app.send(get("/")).await;
        let session = granted(&mut gateway, "/").await;
        session.send("HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n4\r\ngood\r\n");
        app.until("\r\n\r\n4\r\ngood\r\n").await;
        session.send(bad);
        let (rest, ended) = app.rest().await;
        assert!(!text(&rest).contains("0\r\n\r\n") && ended == Ended::Reset, "{:?}", text(&rest));
        session.cancelled().await;
        app.released().await;
    }
}

/// 靠关闭连接定界的响应，只有收到隧道的 END 才算完整。应用已经结束自己的写侧时同样要能分辨。
#[tokio::test]
async fn a_lost_tunnel_is_not_the_end_of_a_response() {
    let mut gateway = Gateway::start(LONG).await;
    for complete in [true, false] {
        for (version, half_closed) in [("1.0", false), ("1.0", true), ("1.1", false)] {
            let lab = patient(gateway.address);
            let mut app = App::open(&lab).await;
            app.send(format!("GET http://h.test/ HTTP/{version}\r\nHost: h\r\nConnection: close\r\n\r\n")).await;
            if half_closed {
                app.finish().await;
            }
            let session = granted(&mut gateway, "/").await;
            session.send("HTTP/1.0 200 OK\r\n\r\nvalid-prefix");
            app.until("valid-prefix").await;
            if complete {
                session.settled().await;
            } else {
                drop(session);
            }
            let (_, ended) = app.rest().await;
            assert_eq!(ended, if complete { Ended::Fin } else { Ended::Reset });
            app.released().await;
        }
    }
}

/// 源站已经结束响应，隧道随后才断开，而应用还在上传。排队等待写出的响应仍是完整的。
#[tokio::test]
async fn a_tunnel_lost_after_the_end_does_not_truncate_the_response() {
    let mut gateway = Gateway::start(LONG).await;
    let lab = patient(gateway.address);
    // 第二条隧道在计量中的阶段。
    let reaches = async |phase: &str| {
        let metrics = &lab.entry.metrics;
        while metrics.sample()["tunnels"][1]["phase"] != phase {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    };
    let mut app = App::open(&lab).await;
    let upload = request("GET", "/second", "Transfer-Encoding: chunked\r\n");
    app.send(get("/first") + &upload + "4\r\npart\r\n").await;
    let first = granted(&mut gateway, "/first").await;
    let mut second = granted(&mut gateway, "/second").await;
    second.until("part\r\n").await;
    // 比排队的缓冲大，入口还没有读到结尾。
    let body = "x".repeat(200_000);
    second.send(format!("HTTP/1.0 200 OK\r\nDate: now\r\n\r\n{body}"));
    second.tunnel.finish();
    soon(reaches("halfClosed")).await;
    drop(second);
    soon(reaches("draining")).await;
    app.send("4\r\nmore\r\n0\r\n\r\n").await;
    app.quiet().await;
    first.send(answer("first"));
    app.expect(&answered("first")).await;
    app.expect("HTTP/1.1 200 OK\r\nDate: now\r\nTransfer-Encoding: chunked\r\nConnection: keep-alive\r\n\r\n").await;
    let received = app.until("\r\n0\r\n\r\n").await;
    assert_eq!(received.matches('x').count(), body.len());
    app.send(get("/third")).await;
    granted(&mut gateway, "/third").await.reply(answer("third")).await;
    app.expect(&answered("third")).await;
    app.leave().await;
}

/// 多出来的字节不属于这条响应，也不影响它的完整性。
#[tokio::test]
async fn bytes_after_a_complete_response_are_dropped() {
    let mut gateway = Gateway::start(LONG).await;
    let mut lab = patient(gateway.address);
    let mut app = App::open(&lab).await;
    for (method, extra) in [("GET", "surplus"), ("HEAD", "body")] {
        app.send(request(method, "/", "")).await;
        let session = granted(&mut gateway, "/").await;
        let head = "HTTP/1.1 200 OK\r\nDate: now\r\nContent-Length: 4\r\n\r\n";
        let body = if method == "GET" { "body" } else { "" };
        session.reply(format!("{head}{body}{extra}")).await;
        app.expect(&format!("{}Connection: keep-alive\r\n\r\n{body}", head.trim_end().to_owned() + "\r\n")).await;
        assert_eq!(lab.events_until("tunnel.closed").await.len(), 2);
    }
    app.quiet().await;
    app.leave().await;
}

/// 排在后面的响应失败，不影响前面的响应完整送达。
#[tokio::test]
async fn a_failed_response_waits_for_its_turn() {
    let mut gateway = Gateway::start(LONG).await;
    for partial in [false, true] {
        let lab = patient(gateway.address);
        let mut app = App::open(&lab).await;
        app.send(get("/first") + &get("/second") + &get("/third")).await;
        let first = granted(&mut gateway, "/first").await;
        let second = granted(&mut gateway, "/second").await;
        let third = granted(&mut gateway, "/third").await;
        first.send("HTTP/1.1 200 OK\r\nDate: now\r\nContent-Length: 10\r\n\r\nfirst");
        app.until("\r\n\r\nfirst").await;
        if partial {
            second.send("HTTP/1.1 200 OK\r\nDate: now\r\nContent-Length: 10\r\n\r\nhalf");
        }
        second.tunnel.finish();
        second.cancelled().await;
        third.cancelled().await;
        app.quiet().await;
        first.send("-done");
        app.expect("-done").await;
        if partial {
            app.expect("HTTP/1.1 200 OK\r\nDate: now\r\nContent-Length: 10\r\nConnection: keep-alive\r\n\r\nhalf")
                .await;
            app.ends(Ended::Reset).await;
        } else {
            app.expect(&refusal("502 Bad Gateway")).await;
            app.ends(Ended::Fin).await;
        }
        app.released().await;
    }
}

/// 复位会丢弃内核里还没送达的数据。前面的响应已经写完但应用还没读到时，要等它送达。
#[tokio::test]
async fn a_reset_does_not_cut_off_the_response_before_it() {
    let mut gateway = Gateway::start(LONG).await;
    // 有的大小只占满应用的接收缓冲，有的还会留在入口的发送缓冲里。
    for size in [100_000, 300_000, 600_000, 1_200_000] {
        for reads in [true, false] {
            let body = pattern(size);
            let lab = impatient(&gateway, ROOMY);
            let mut app = App::open(&lab).await;
            app.send(get("/complete") + &get("/truncated")).await;
            let first = granted(&mut gateway, "/complete").await;
            let second = granted(&mut gateway, "/truncated").await;
            second.send("HTTP/1.1 200 OK\r\nDate: now\r\nContent-Length: 10\r\n\r\nhalf");
            second.tunnel.finish();
            first.send(format!("HTTP/1.1 200 OK\r\nDate: now\r\nContent-Length: {size}\r\n\r\n"));
            first.send(&body);
            if reads {
                tokio::time::sleep(ROOMY / 3).await;
                app.until("\r\n\r\n").await;
                assert!(app.take(size).await == body);
                app.until("\r\n\r\nhalf").await;
                app.ends(Ended::Reset).await;
            }
            // 应用一直不读时，等待仍然有限。
            app.released().await;
        }
    }
}

/// 应用离开后，已经接通的隧道全部取消，排队的请求不再建链。
#[tokio::test]
async fn an_application_reset_cancels_everything() {
    let mut gateway = Gateway::start(LONG).await;
    for queued in [
        request("PUT", "/queued", "Content-Length: 4\r\n") + "body",
        "CONNECT queued.test:443 HTTP/1.1\r\n\r\nearly".to_owned(),
    ] {
        let mut lab = patient(gateway.address);
        let mut app = App::open(&lab).await;
        app.send(get("/one") + &get("/two") + &queued).await;
        let first = granted(&mut gateway, "/one").await;
        // 第二条还在等目标应答。
        let second = gateway.to("/two").await;
        app.quiet().await;
        let connections = gateway.connections();
        app.leave().await;
        first.cancelled().await;
        second.cancelled().await;
        assert_eq!(gateway.connections(), connections);
        let mut events: Vec<_> = [lab.event().await, lab.event().await, lab.event().await]
            .iter()
            .map(|event| (event["kind"].as_str().unwrap().to_owned(), event["code"].as_str().map(str::to_owned)))
            .collect();
        events.sort();
        let aborted = Some("ABORT_ERR".to_owned());
        assert_eq!(
            events,
            [
                ("tunnel.failed".into(), aborted.clone()),
                ("tunnel.interrupted".into(), aborted),
                ("tunnel.opened".into(), None),
            ]
        );
    }
}

/// 出口还没有完成 TLS 时应用离开，不必等到建链期限。
#[tokio::test]
async fn a_reset_cancels_an_opening_at_its_first_stage() {
    let silent = Origin::start().await;
    for head in [get("/"), "CONNECT h.test:443 HTTP/1.1\r\n\r\n".to_owned()] {
        let mut lab = patient(([127, 0, 0, 1], silent.port).into());
        let mut app = App::open(&lab).await;
        app.send(head).await;
        let mut hello = silent.next().await;
        app.leave().await;
        hello.rest().await;
        let event = lab.event().await;
        assert_eq!((&event["code"], &event["stage"]), (&"ABORT_ERR".into(), &"TCP/TLS".into()));
    }
}

/// 不再读取请求之后，应用复位仍要立即取消：它可能已经结束写侧，也可能声明了这是最后一条。
/// 只结束写侧不是离开。
#[tokio::test]
async fn a_reset_cancels_the_last_request_at_once() {
    let mut gateway = Gateway::start(LONG).await;
    for half_closed in [true, false] {
        let mut lab = patient(gateway.address);
        let mut app = App::open(&lab).await;
        if half_closed {
            app.send(get("/")).await;
            app.finish().await;
        } else {
            app.send(request("GET", "/", "Connection: close\r\n") + "ignored").await;
        }
        let session = granted(&mut gateway, "/").await;
        app.quiet().await;
        app.leave().await;
        session.cancelled().await;
        let events = lab.events_until("tunnel.interrupted").await;
        assert_eq!((events.len(), &events[1]["code"]), (2, &"ABORT_ERR".into()));
    }
}

/// CONNECT 的应用先结束写侧再复位。再有内容要写给它时发现无法送达，隧道随之取消，不会当作正常结束。
#[tokio::test]
async fn a_tunnel_is_cancelled_when_its_application_can_no_longer_receive() {
    let mut gateway = Gateway::start(LONG).await;
    let lab = patient(gateway.address);
    let mut app = App::open(&lab).await;
    app.send("CONNECT h.test:443 HTTP/1.1\r\n\r\ncomplete request").await;
    let mut session = gateway.next().await;
    session.grant();
    app.expect("HTTP/1.1 200 Connection Established\r\n\r\n").await;
    app.finish().await;
    assert_eq!(session.take(16).await, b"complete request");
    assert_eq!(soon(session.tunnel.read()).await, Ok(None));
    let released = app.depart();
    session.send("undeliverable");
    session.cancelled().await;
    soon(released).await.unwrap();
}

/// 上传因为反压停读时，也要及时发现应用已经复位。
#[tokio::test]
async fn a_reset_is_noticed_while_the_upload_is_blocked() {
    let mut gateway = Gateway::start(LONG).await;
    let mut lab = patient(gateway.address);
    let mut app = App::open(&lab).await;
    let body = pattern(24 << 20);
    app.send(request("POST", "/", &format!("Content-Length: {}\r\n", body.len()))).await;
    let session = granted(&mut gateway, "/").await;
    assert!(app.fill_up(&body).await < body.len());
    // 应用写满了窗口时，macOS 偶尔会丢弃它的复位，要到保活探测（30 秒）才能得知。无进展期限更长，不会是它起作用。
    let limit = Duration::from_secs(if cfg!(target_os = "macos") { 40 } else { 3 });
    tokio::time::timeout(limit, app.depart()).await.expect("入口没有释放连接").unwrap();
    soon(session.tunnel.failed()).await;
    let events = lab.events_until("tunnel.interrupted").await;
    assert_eq!((events.len(), &events[1]["code"]), (2, &"ABORT_ERR".into()));
}

/// 只收到部分请求头时应用复位。没有业务请求可以承接这个错误，要单独记录。
#[tokio::test]
async fn a_reset_before_the_first_request_is_recorded_once() {
    let gateway = Gateway::start(LONG).await;
    let mut lab = patient(gateway.address);
    let mut app = App::open(&lab).await;
    app.send("GET http://h.test/ HTTP/1.1\r\nHost").await;
    app.quiet().await;
    app.leave().await;
    let event = lab.event().await;
    assert_eq!((&event["kind"], &event["code"]), (&"client.rejected".into(), &"ECONNRESET".into()));
    assert_eq!(gateway.connections(), 0);
}

/// 建链失败的应答不能因为接收缓冲里还有早到的数据而丢失。
#[tokio::test]
async fn refused_tunnels_answer_despite_unread_data() {
    let mut gateway = Gateway::start(LONG).await;
    for (status, reply) in [(5, "502 Bad Gateway"), (2, "502 Bad Gateway"), (6, "504 Gateway Timeout")] {
        for head in
            ["CONNECT h.test:443 HTTP/1.1\r\n\r\n".to_owned(), request("POST", "/", "Content-Length: 1000000000\r\n")]
        {
            let lab = patient(gateway.address);
            let mut app = App::open(&lab).await;
            app.send(head).await;
            app.send(pattern(200_000)).await;
            gateway.next().await.refuse(status).await;
            // 应用一直在发送，直到读到应答才停下。
            let (mut input, mut output) = app.stream.split();
            let uploading = async {
                loop {
                    output.write_all(&[7; 10_000]).await.unwrap();
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
            };
            let mut received = Vec::new();
            let reading = input.read_to_end(&mut received);
            tokio::select! {
                ended = soon(reading) => assert_eq!(ended.unwrap(), refusal(reply).len()),
                never = uploading => never,
            }
            assert_eq!(text(&received), refusal(reply));
            app.released().await;
        }
    }
    // 目标写法有误时不建链。
    for bad in ["h.test:0", "h.test:99999", "[::1", "/x"] {
        let connections = gateway.connections();
        let mut lab = patient(gateway.address);
        let mut app = App::open(&lab).await;
        app.send(format!("CONNECT {bad} HTTP/1.1\r\n\r\nearly")).await;
        let (reply, ended) = app.rest().await;
        assert_eq!((&text(&reply)[..], ended), (BAD, Ended::Fin), "{bad}");
        app.released().await;
        let event = lab.event().await;
        assert_eq!((&event["protocol"], &event["code"]), (&"CONNECT".into(), &"ERR_HTTP_TARGET".into()));
        assert_eq!(gateway.connections(), connections);
    }
}

/// 出口自己的结果也按同样的状态码应答，并且只访问获准的目标。
#[tokio::test]
async fn exit_refusals_become_gateway_errors() {
    let origin = Origin::start().await;
    let exit = TestExit::start(|config| config.allow_target = Some(Target::new("127.0.0.1", origin.port))).await;
    for head in [
        format!("GET http://localhost:{}/ HTTP/1.1\r\nHost: h\r\n\r\n", origin.port),
        format!("CONNECT localhost:{} HTTP/1.1\r\n\r\n", origin.port),
    ] {
        let lab = patient(exit.address);
        let mut app = App::open(&lab).await;
        app.send(head).await;
        app.expect(&refusal("502 Bad Gateway")).await;
        app.ends(Ended::Fin).await;
        app.released().await;
    }
    origin.untouched().await;
}

/// 建链期限覆盖每个阶段，到期后回 504 并断开出口。
#[tokio::test]
async fn an_unanswered_opening_times_out() {
    // 连 TLS 都没有应答。
    let short = Duration::from_millis(200);
    let silent = Origin::start().await;
    for head in [get("/"), "CONNECT h.test:443 HTTP/1.1\r\n\r\n".to_owned()] {
        let lab = TestEntry::with(([127, 0, 0, 1], silent.port).into(), TOKEN, None, short, LONG);
        let mut app = App::open(&lab).await;
        app.send(&head).await;
        let mut hello = silent.next().await;
        app.expect(&refusal("504 Gateway Timeout")).await;
        app.ends(Ended::Fin).await;
        hello.rest().await;
        app.released().await;
    }
    // 认证通过，但迟迟没有目标的结果。期限要足够完成前面的握手。
    let short = Duration::from_millis(1_200);
    let mut gateway = Gateway::start(LONG).await;
    for head in [get("/"), "CONNECT h.test:443 HTTP/1.1\r\n\r\n".to_owned()] {
        let lab = TestEntry::with(gateway.address, TOKEN, None, short, LONG);
        let mut app = App::open(&lab).await;
        app.send(&head).await;
        let session = gateway.next().await;
        app.expect(&refusal("504 Gateway Timeout")).await;
        app.ends(Ended::Fin).await;
        session.cancelled().await;
        app.released().await;
    }
}

/// 等着到期的用例使用的期限。
const STALL: Duration = Duration::from_millis(400);
/// 证明不会到期的用例使用的期限，给繁忙的机器留出余量。
const ROOMY: Duration = Duration::from_secs(3);

/// 源站一直没有给出响应头时回 504，已经开始的响应只能复位。
#[tokio::test]
async fn silent_origins_run_into_the_stall_limit() {
    let mut gateway = Gateway::start(LONG).await;
    for (sent, prefix) in [
        ("", None),
        ("HTTP/1.1 200 OK\r\nContent", None),
        ("HTTP/1.1 200 OK\r\nContent-Length: 30\r\n\r\npart", Some("part")),
    ] {
        let mut lab = impatient(&gateway, STALL);
        let mut app = App::open(&lab).await;
        let started = Instant::now();
        app.send(get("/")).await;
        let session = granted(&mut gateway, "/").await;
        session.send(sent);
        match prefix {
            None => {
                app.expect(&refusal("504 Gateway Timeout")).await;
                app.ends(Ended::Fin).await;
            }
            Some(prefix) => {
                app.until("\r\n\r\n").await;
                app.expect(prefix).await;
                app.ends(Ended::Reset).await;
            }
        }
        assert!(started.elapsed() >= STALL, "{:?}", started.elapsed());
        session.cancelled().await;
        app.released().await;
        let events = lab.events_until("tunnel.interrupted").await;
        assert_eq!((&events[1]["code"], &events[1]["message"]), (&"ETIMEDOUT".into(), &"请求无进展".into()));
    }
}

/// 上传、响应头的每一段和写给应用的数据都算进展，只有彻底停住才计时。
#[tokio::test]
async fn any_progress_restarts_the_stall_limit() {
    let mut gateway = Gateway::start(LONG).await;
    let lab = impatient(&gateway, ROOMY);
    let mut app = App::open(&lab).await;
    let started = Instant::now();
    app.send(request("POST", "/", "Content-Length: 3\r\n")).await;
    let mut session = granted(&mut gateway, "/").await;
    for _ in 0..3 {
        tokio::time::sleep(ROOMY / 3).await;
        app.send("u").await;
    }
    assert_eq!(session.take(3).await, b"uuu");
    for part in ["HTTP/1.1 200 OK\r\nDate: now\r\nContent-", "Length: 6\r\n\r\n", "abc", "def"] {
        tokio::time::sleep(ROOMY / 3).await;
        session.send(part);
    }
    app.expect(&answered("abcdef")).await;
    assert!(started.elapsed() > ROOMY * 2);
    app.leave().await;
}

/// 隧道心跳和同一连接上其他请求的流量都不能替静默的请求续期。
#[tokio::test]
async fn only_its_own_progress_keeps_a_request_alive() {
    let stall = ROOMY;
    // 静默期间至少有两次心跳。
    let mut gateway = Gateway::start(stall).await;
    let lab = impatient(&gateway, stall);
    let mut app = App::open(&lab).await;
    app.send(get("/stream") + &get("/ready") + &get("/silent")).await;
    let stream = granted(&mut gateway, "/stream").await;
    let ready = granted(&mut gateway, "/ready").await;
    let silent = granted(&mut gateway, "/silent").await;
    ready.reply(answer("ready")).await;
    stream.send("HTTP/1.1 200 OK\r\nDate: now\r\nContent-Length: 100\r\n\r\n");
    let mut written = 0;
    let cancelled = silent.cancelled();
    tokio::pin!(cancelled);
    loop {
        tokio::select! {
            () = &mut cancelled => break,
            () = tokio::time::sleep(stall / 6) => {
                stream.send("x");
                written += 1;
            }
        }
    }
    assert!(written >= 3, "静默期间前一条响应一直有进展");
    // 再等超过一个期限：已经收全的响应只是在排队，不计时。
    for _ in 0..8 {
        tokio::time::sleep(stall / 6).await;
        stream.send("x");
        written += 1;
    }
    stream.send("x".repeat(100 - written));
    app.expect(&answered(&"x".repeat(100))).await;
    app.expect(&answered("ready")).await;
    app.expect(&refusal("504 Gateway Timeout")).await;
    app.ends(Ended::Fin).await;
    app.released().await;
}

/// 后一条请求没有待写的内容，前一条写完不算它的进展。
#[tokio::test]
async fn reaching_the_front_of_the_queue_does_not_extend_a_silent_request() {
    let mut gateway = Gateway::start(LONG).await;
    let lab = impatient(&gateway, ROOMY);
    let mut app = App::open(&lab).await;
    app.send(get("/first") + &get("/silent")).await;
    let first = granted(&mut gateway, "/first").await;
    let silent = granted(&mut gateway, "/silent").await;
    let advance = async || {
        tokio::time::pause();
        tokio::time::advance(ROOMY * 2 / 3).await;
        tokio::time::resume();
    };
    advance().await;
    first.reply(answer("first")).await;
    app.expect(&answered("first")).await;
    advance().await;
    // 静默已超过一个期限，距前一条写完还不到一个期限。
    tokio::time::timeout(ROOMY / 6, app.expect(&refusal("504 Gateway Timeout")))
        .await
        .expect("静默请求不应因轮到它写出而续期");
    app.ends(Ended::Fin).await;
    silent.cancelled().await;
    app.released().await;
}

/// 排队的响应在收全之前停住：前面的响应照常送达，轮到它时才复位。
#[tokio::test]
async fn a_stalled_response_behind_a_live_one_fails_in_turn() {
    let mut gateway = Gateway::start(LONG).await;
    let mut lab = impatient(&gateway, ROOMY);
    let mut app = App::open(&lab).await;
    app.send(get("/stream") + &get("/partial")).await;
    let stream = granted(&mut gateway, "/stream").await;
    let partial = granted(&mut gateway, "/partial").await;
    partial.send("HTTP/1.1 200 OK\r\nDate: now\r\nContent-Length: 10\r\n\r\nhalf");
    stream.send("HTTP/1.1 200 OK\r\nDate: now\r\nContent-Length: 10\r\n\r\n");
    for _ in 0..9 {
        tokio::time::sleep(ROOMY / 6).await;
        stream.send("x");
    }
    partial.cancelled().await;
    stream.send("x");
    app.expect(&answered("xxxxxxxxxx")).await;
    app.expect("HTTP/1.1 200 OK\r\nDate: now\r\nContent-Length: 10\r\nConnection: keep-alive\r\n\r\nhalf").await;
    app.ends(Ended::Reset).await;
    app.released().await;
    let events = lab.events_until("tunnel.interrupted").await;
    assert_eq!(events.last().unwrap()["code"], "ETIMEDOUT");
}

/// 源站停止读取上传。期限内恢复就继续，否则算请求超时。
#[tokio::test]
async fn a_blocked_upload_is_bounded() {
    let mut gateway = Gateway::start(LONG).await;
    let body = pattern(24 << 20);
    for resumes in [true, false] {
        let lab = impatient(&gateway, ROOMY);
        let mut app = App::open(&lab).await;
        app.send(request("PUT", "/", &format!("Content-Length: {}\r\n", body.len()))).await;
        let mut session = granted(&mut gateway, "/").await;
        let (mut input, mut output) = app.stream.split();
        let uploading = output.write_all(&body);
        if resumes {
            let receiving = async {
                tokio::time::sleep(ROOMY / 3).await;
                assert!(session.take(body.len()).await == body);
                session.send(answer("stored"));
            };
            let (sent, ()) = soon(async { tokio::join!(uploading, receiving) }).await;
            sent.unwrap();
            app.expect(&answered("stored")).await;
            app.leave().await;
        } else {
            let mut reply = vec![0; refusal("504 Gateway Timeout").len()];
            let reading = input.read_exact(&mut reply);
            tokio::select! {
                read = soon(reading) => assert_eq!(read.unwrap(), refusal("504 Gateway Timeout").len()),
                sent = uploading => panic!("源站没有读取，不应写完：{sent:?}"),
            }
            assert_eq!(text(&reply), refusal("504 Gateway Timeout"));
            soon(session.tunnel.failed()).await;
            app.released().await;
        }
    }
}

/// 应用停止读取响应。期限内恢复就继续，否则复位，让它知道内容不完整。
#[tokio::test]
async fn a_blocked_download_is_bounded() {
    let mut gateway = Gateway::start(LONG).await;
    let body = pattern(24 << 20);
    for resumes in [true, false] {
        let mut lab = impatient(&gateway, ROOMY);
        let mut app = App::open(&lab).await;
        app.send(get("/large")).await;
        let session = granted(&mut gateway, "/large").await;
        session.send(format!("HTTP/1.1 200 OK\r\nDate: now\r\nContent-Length: {}\r\n\r\n", body.len()));
        session.send(&body);
        if resumes {
            tokio::time::sleep(ROOMY / 3).await;
            app.until("\r\n\r\n").await;
            assert!(app.take(body.len()).await == body);
            app.leave().await;
        } else {
            soon(session.tunnel.failed()).await;
            // 应用没有在读，等它收下剩余内容没有意义，到期时立即复位。
            let expired = Instant::now();
            app.until_reset().await;
            assert!(expired.elapsed() < ROOMY / 2, "{:?}", expired.elapsed());
            let (received, ended) = app.rest().await;
            assert!(received.len() < body.len() && ended == Ended::Reset);
            app.released().await;
            let events = lab.events_until("tunnel.interrupted").await;
            assert_eq!(events.last().unwrap()["code"], "ETIMEDOUT");
        }
    }
}

/// 入口自己的应答也可能写不出去。同样要有期限，否则连接永远不会释放。
///
/// macOS 会持续扩大两端的缓冲，没有办法让这么短的应答写不出去。
#[cfg(not(target_os = "macos"))]
#[tokio::test]
async fn replies_of_the_entry_itself_are_bounded() {
    let mut gateway = Gateway::start(LONG).await;
    let mut lab = impatient(&gateway, STALL);
    let mut app = App::blocked(&lab).await;
    app.send(request("GET", "/", "Expect: something\r\n")).await;
    app.until_reset().await;
    app.released().await;

    // CONNECT 的状态行没有写完就不能转发，隧道按中断处理。
    let mut app = App::blocked(&lab).await;
    app.send("CONNECT h.test:443 HTTP/1.1\r\n\r\nearly").await;
    let session = gateway.next().await;
    session.grant();
    app.until_reset().await;
    session.cancelled().await;
    app.released().await;
    let events = lab.events_until("tunnel.interrupted").await;
    assert_eq!((events.len(), &events[1]["code"]), (2, &"ETIMEDOUT".into()));
}

/// 提前应答之后，剩余的上传仍算进展。应用不再上传，也不结束时，连接到期后复位。
#[tokio::test]
async fn an_abandoned_upload_is_bounded() {
    let mut gateway = Gateway::start(LONG).await;
    let mut lab = impatient(&gateway, ROOMY);
    let mut app = App::open(&lab).await;
    app.send(request("POST", "/", "Content-Length: 1000\r\n") + "x").await;
    let mut session = granted(&mut gateway, "/").await;
    session.until("x").await;
    session.reply("HTTP/1.1 413 Too Large\r\nDate: now\r\nContent-Length: 0\r\n\r\n").await;
    app.expect("HTTP/1.1 413 Too Large\r\nDate: now\r\nContent-Length: 0\r\nConnection: keep-alive\r\n\r\n").await;
    for _ in 0..4 {
        tokio::time::sleep(ROOMY / 3).await;
        app.send("x").await;
    }
    app.quiet().await;
    app.ends(Ended::Reset).await;
    app.released().await;
    let events = lab.events_until("tunnel.interrupted").await;
    assert_eq!(events.last().unwrap()["code"], "ETIMEDOUT");
}

/// 空闲的连接到期后正常关闭。
#[tokio::test]
async fn idle_connections_are_closed_quietly() {
    let mut gateway = Gateway::start(LONG).await;
    let mut lab = impatient(&gateway, ROOMY);
    let mut app = App::open(&lab).await;
    app.send(get("/")).await;
    granted(&mut gateway, "/").await.reply(answer("ok")).await;
    app.expect(&answered("ok")).await;
    // 陆续到达的部分请求头会重新计时。
    let started = Instant::now();
    for byte in ["G", "E", "T", " "] {
        tokio::time::sleep(ROOMY / 3).await;
        app.send(byte).await;
    }
    app.ends(Ended::Fin).await;
    assert!(started.elapsed() > ROOMY * 2);
    app.released().await;
    assert_eq!(lab.events_until("tunnel.closed").await.len(), 2);
    let quiet = tokio::time::timeout(PAUSE, lab.event()).await;
    assert!(quiet.is_err(), "空闲回收不是错误：{quiet:?}");
}

/// 建链期间只受建链期限约束，之后的 CONNECT 隧道可以长期空闲。
#[tokio::test]
async fn opening_and_tunnels_are_not_subject_to_http_limits() {
    let mut gateway = Gateway::start(LONG).await;
    let lab = impatient(&gateway, STALL);
    let mut app = App::open(&lab).await;
    app.send(get("/")).await;
    let mut session = gateway.next().await;
    tokio::time::sleep(STALL * 2).await;
    session.grant();
    session.until("\r\n\r\n").await;
    session.reply(answer("ok")).await;
    app.expect(&answered("ok")).await;
    app.send("CONNECT h.test:443 HTTP/1.1\r\n\r\n").await;
    let mut session = gateway.next().await;
    tokio::time::sleep(STALL * 2).await;
    session.grant();
    app.expect("HTTP/1.1 200 Connection Established\r\n\r\n").await;
    tokio::time::sleep(STALL * 2).await;
    app.send("late").await;
    assert_eq!(session.take(4).await, b"late");
    app.leave().await;
}

/// 首条请求头有 30 秒空闲期限。
#[tokio::test(start_paused = true)]
async fn the_first_request_must_arrive_in_time() {
    let mut lab = patient(([127, 0, 0, 1], 9).into());
    let mut app = App::open(&lab).await;
    let started = Instant::now();
    app.send("GET http://h.test/ HTTP/1.1\r\n").await;
    assert_eq!(app.stream.read(&mut [0; 1]).await.unwrap(), 0);
    assert!(started.elapsed() >= Duration::from_secs(30));
    tokio::time::resume();
    let event = lab.event().await;
    assert_eq!((&event["kind"], &event["code"]), (&"client.rejected".into(), &"ETIMEDOUT".into()));
    assert!(event.get("protocol").is_none());
}
