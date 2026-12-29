//! 同一连接上多条请求的调度：并行、独占、按序应答与停读。

#[path = "support/lab.rs"]
mod lab;
#[path = "support/http.rs"]
mod support;

use lab::*;
use serde_json::json;
use std::time::Duration;
use support::*;
use wataru_base::resolve::Resolver;

/// 向 [`host`] 发送的请求，配合逐条控制的出口使用。
fn request(method: &str, path: &str, extra: &str) -> String {
    let host = host(path);
    format!("{method} http://{host}{path} HTTP/1.1\r\nHost: {host}\r\n{extra}\r\n")
}

fn get(path: &str) -> String {
    request("GET", path, "")
}

/// 出口接通目标后读完请求头，核对方法与路径。
async fn granted(gateway: &mut Gateway, line: &str) -> Session {
    let (method, path) = line.split_once(' ').unwrap();
    let mut session = gateway.to(path).await;
    session.grant();
    let head = session.until("\r\n\r\n").await;
    assert!(head.starts_with(&format!("{method} http://{}{path} HTTP/1.1\r\n", host(path))), "{head}");
    session
}

#[tokio::test]
async fn safe_requests_run_together_and_are_answered_in_order() {
    let mut gateway = Gateway::start(LONG).await;
    for cut in CUTS {
        let lab = patient(gateway.address);
        let mut app = App::with_cut(&lab, cut).await;
        // 两条请求之间多余的空行可以忽略。
        let rest = [("HEAD", "/second"), ("OPTIONS", "/third"), ("TRACE", "/fourth")];
        app.send(get("/first") + "\r\n\r\n" + &rest.map(|(method, path)| request(method, path, "")).concat()).await;
        // 第一条还在等目标应答，后面的照常送达并先得到响应。
        let mut first = gateway.to("/first").await;
        let second = granted(&mut gateway, "HEAD /second").await;
        let third = granted(&mut gateway, "OPTIONS /third").await;
        granted(&mut gateway, "TRACE /fourth").await.reply(answer("fourth")).await;
        third.send(answer("third"));
        second.send("HTTP/1.1 200 OK\r\nDate: now\r\nContent-Length: 9\r\n\r\n");
        app.quiet().await;
        first.grant();
        first.until("\r\n\r\n").await;
        app.quiet().await;
        first.send(answer("first"));
        app.expect(&answered("first")).await;
        app.expect("HTTP/1.1 200 OK\r\nDate: now\r\nContent-Length: 9\r\nConnection: keep-alive\r\n\r\n").await;
        app.expect(&(answered("third") + &answered("fourth"))).await;
        app.leave().await;
    }
}

#[tokio::test]
async fn at_most_four_requests_run_at_once() {
    let mut gateway = Gateway::start(LONG).await;
    let lab = patient(gateway.address);
    let mut app = App::open(&lab).await;
    app.send((0..6).map(|n| get(&format!("/{n}"))).collect::<String>()).await;
    let mut running = Vec::new();
    for n in 0..4 {
        running.push(granted(&mut gateway, &format!("GET /{n}")).await);
    }
    // 后面的响应先完成也不会空出名额：它还没有写给应用。
    running[3].send(answer("3"));
    app.quiet().await;
    assert_eq!(gateway.connections(), 4);
    for n in 0..6 {
        if n != 3 {
            running[n].send(answer(&n.to_string()));
        }
        app.expect(&answered(&n.to_string())).await;
        if n + 4 < 6 {
            running.push(granted(&mut gateway, &format!("GET /{}", n + 4)).await);
        }
    }
    assert_eq!(gateway.connections(), 6);
    app.leave().await;
}

#[tokio::test]
async fn other_methods_wait_for_everything_before_them_and_hold_back_everything_after() {
    let mut gateway = Gateway::start(LONG).await;
    for cut in CUTS {
        for method in ["PUT", "DELETE", "QUERY", "CUSTOM"] {
            let lab = patient(gateway.address);
            let mut app = App::with_cut(&lab, cut).await;
            app.send(get("/a") + &get("/b") + &request(method, "/c", "Content-Length: 4\r\n") + "body" + &get("/d"))
                .await;
            let first = granted(&mut gateway, "GET /a").await;
            let second = granted(&mut gateway, "GET /b").await;
            let before = gateway.connections();
            first.send(answer("a"));
            app.expect(&answered("a")).await;
            app.quiet().await;
            assert_eq!(gateway.connections(), before, "前一条 GET 还没有完成");
            second.send(answer("b"));
            app.expect(&answered("b")).await;
            let mut third = granted(&mut gateway, &format!("{method} /c")).await;
            assert_eq!(third.take(4).await, b"body");
            app.quiet().await;
            assert_eq!(gateway.connections(), before + 1, "独占的请求还没有完成");
            third.send(answer("c"));
            app.expect(&answered("c")).await;
            granted(&mut gateway, "GET /d").await.reply(answer("d")).await;
            app.expect(&answered("d")).await;
            app.leave().await;
        }
    }
}

/// 名额要等请求体读完才归还：响应已经写完，后面的字节仍属于这条请求。
#[tokio::test]
async fn an_early_response_does_not_start_the_next_request() {
    let mut gateway = Gateway::start(LONG).await;
    for cut in CUTS {
        for (framing, one, forwarded, two) in [
            ("Content-Length: 524288\r\n", "x", "x", "x".repeat(524_287)),
            ("Transfer-Encoding: chunked\r\n", "5\r\npa", "a\r\n", "rt \r\n0\r\n\r\n".to_owned()),
        ] {
            let lab = patient(gateway.address);
            let mut app = App::with_cut(&lab, cut).await;
            app.send(request("POST", "/upload", framing) + one).await;
            let mut session = granted(&mut gateway, "POST /upload").await;
            // 应答之前已经发出的部分照常送达，可能比请求头晚一步。
            session.until(forwarded).await;
            // 剩余的上传就地读掉，不再发给源站。
            session.reply("HTTP/1.1 413 Too Large\r\nDate: now\r\nContent-Length: 0\r\n\r\n").await;
            app.expect("HTTP/1.1 413 Too Large\r\nDate: now\r\nContent-Length: 0\r\nConnection: keep-alive\r\n\r\n")
                .await;
            app.quiet().await;
            app.send(two + &get("/next")).await;
            granted(&mut gateway, "GET /next").await.reply(answer("next")).await;
            app.expect(&answered("next")).await;
            app.leave().await;
        }
    }
}

/// 源站给出响应后不再读取上传。应用的发送正被堵住，仍要马上读到响应，之后连接可以继续使用。
#[tokio::test]
async fn an_early_response_reaches_an_application_whose_upload_is_blocked() {
    let mut gateway = Gateway::start(LONG).await;
    let lab = patient(gateway.address);
    let mut app = App::open(&lab).await;
    let body = pattern(24 << 20);
    app.send(request("POST", "/upload", &format!("Content-Length: {}\r\n", body.len()))).await;
    let session = granted(&mut gateway, "POST /upload").await;
    let sent = app.fill_up(&body).await;
    assert!(sent < body.len(), "源站没有读取，上传应当停住");
    session.send(answer("enough"));
    app.expect(&answered("enough")).await;
    app.send(&body[sent..]).await;
    app.send(get("/next")).await;
    granted(&mut gateway, "GET /next").await.reply(answer("next")).await;
    app.expect(&answered("next")).await;
    app.leave().await;
}

/// 应用发完才读，源站拒收后只写不读。响应也写不动时，仍须按报文边界排空上传。
#[tokio::test]
async fn a_large_refusal_reaches_an_application_that_finishes_uploading_before_reading() {
    let mut gateway = Gateway::start(LONG).await;
    let lab = TestEntry::with(gateway.address, TOKEN, None, LONG, Duration::from_secs(3));
    let mut app = App::cramped(&lab).await;
    let upload = pattern(24 << 20);
    app.send(request("POST", "/upload", &format!("Content-Length: {}\r\n", upload.len()))).await;
    let session = granted(&mut gateway, "POST /upload").await;
    let sent = app.fill_up(&upload).await;
    assert!(sent < upload.len(), "上传应当已经堵住");
    let response = pattern(2 << 20);
    let head = format!("HTTP/1.1 413 Too Large\r\nDate: now\r\nContent-Length: {}\r\n", response.len());
    session.send(format!("{head}\r\n"));
    session.send(&response);
    app.send(&upload[sent..]).await;
    app.send(get("/next")).await;
    app.expect(&format!("{head}Connection: keep-alive\r\n\r\n")).await;
    assert!(app.take(response.len()).await == response);
    granted(&mut gateway, "GET /next").await.reply(answer("next")).await;
    app.expect(&answered("next")).await;
    assert_eq!(gateway.connections(), 2);
    app.leave().await;
}

/// 前序请求还没有应答，第二条的最后一段恰好填满响应队列。此时应用和源站都不再读对方的数据。
#[tokio::test]
async fn a_full_final_segment_still_releases_a_blocked_upload() {
    let mut gateway = Gateway::start(LONG).await;
    let lab = patient(gateway.address);
    let mut app = App::open(&lab).await;
    let upload = pattern(24 << 20);
    app.send(get("/slow") + &request("GET", "/upload", &format!("Content-Length: {}\r\n", upload.len()))).await;
    let first = granted(&mut gateway, "GET /slow").await;
    let second = granted(&mut gateway, "GET /upload").await;
    let sent = app.fill_up(&upload).await;
    assert!(sent < upload.len(), "上传应当已经堵住");
    let mut body = "r".repeat(64 * 1024);
    let header = answered(&body).len() - body.len();
    body.truncate(body.len() - header);
    assert_eq!(answered(&body).len(), 64 * 1024);
    second.send(answer(&body));
    tokio::time::timeout(LONG, app.send(&upload[sent..])).await.expect("响应收全后必须继续接收上传");
    app.send(get("/next")).await;
    granted(&mut gateway, "GET /next").await.reply(answer("next")).await;
    first.reply(answer("first")).await;
    app.expect(&(answered("first") + &answered(&body) + &answered("next"))).await;
    assert_eq!(gateway.connections(), 3);
    app.leave().await;
}

/// 源站可以边读边写，连错误详情也可能取决于剩余的上传。
#[tokio::test]
async fn a_response_can_stream_while_the_upload_continues() {
    let mut gateway = Gateway::start(LONG).await;
    for status in ["200 OK", "422 Unprocessable Content", "500 Internal Server Error"] {
        let before = gateway.connections();
        let lab = TestEntry::with(gateway.address, TOKEN, None, LONG, Duration::from_secs(3));
        let mut app = App::open(&lab).await;
        app.send(request("POST", "/echo", "Content-Length: 6\r\n") + "one").await;
        let mut session = granted(&mut gateway, "POST /echo").await;
        assert_eq!(session.take(3).await, b"one");
        let head = format!("HTTP/1.1 {status}\r\nDate: now\r\nContent-Length: 6\r\n");
        session.send(format!("{head}\r\none"));
        app.expect(&format!("{head}Connection: keep-alive\r\n\r\none")).await;
        app.send("two").await;
        assert_eq!(session.take(3).await, b"two");
        session.reply("two").await;
        app.expect("two").await;
        app.leave().await;
        assert_eq!(gateway.connections(), before + 1);
    }
}

/// 很多客户端发完整个请求才开始读。最后一条响应还没送达时也要接收剩余的上传，否则双方互相等待。
#[tokio::test]
async fn an_application_may_send_everything_before_it_reads_the_last_response() {
    let mut gateway = Gateway::start(LONG).await;
    let upload = pattern(8 << 20);
    // 不完整的响应送达之后随即复位。macOS 不采用这么小的接收缓冲，响应总能立即送达，构造不出这种等待。
    let missing: &[usize] = if cfg!(target_os = "macos") { &[0] } else { &[0, 1] };
    // 一种系统缓冲装得下，只是还没有送达；另一种连写都没有写完。
    for size in [30_000, 100_000] {
        for &missing in missing {
            let lab = patient(gateway.address);
            let mut app = App::cramped(&lab).await;
            app.send(request("POST", "/", &format!("Connection: close\r\nContent-Length: {}\r\n", upload.len()))).await;
            let session = granted(&mut gateway, "POST /").await;
            let head = format!("HTTP/1.1 200 OK\r\nDate: now\r\nContent-Length: {}\r\n", size + missing);
            let body = "r".repeat(size);
            session.send(format!("{head}\r\n{body}"));
            // 隧道结束时，入口已经收到全部响应。
            if missing == 0 {
                session.settled().await;
            } else {
                session.tunnel.finish();
                session.cancelled().await;
            }
            app.send(&upload).await;
            app.expect(&format!("{head}Connection: close\r\n\r\n{body}")).await;
            app.ends(if missing == 0 { Ended::Fin } else { Ended::Reset }).await;
            app.released().await;
        }
    }
}

/// 已解析的请求还不能开始时必须停读，不能把后面的内容都收进内存。
#[tokio::test]
async fn reading_stops_while_a_request_is_waiting() {
    let mut gateway = Gateway::start(LONG).await;
    let lab = patient(gateway.address);
    let body = pattern(16 << 20);
    for (ahead, waiting) in [(1, "PUT"), (4, "GET")] {
        let mut app = App::open(&lab).await;
        let batch: String = (0..ahead).map(|n| get(&format!("/{n}"))).collect();
        app.send(batch + &request(waiting, "/waiting", &format!("Content-Length: {}\r\n", body.len()))).await;
        let mut running = Vec::new();
        for n in 0..ahead {
            running.push(granted(&mut gateway, &format!("GET /{n}")).await);
        }
        // 直到两端的内核缓冲都写满。
        let sent = app.fill_up(&body).await;
        assert!(sent < body.len(), "请求还没开始就读走了全部上传");
        let connections = gateway.connections();
        // 恢复之后一个字节也不能丢。
        for (n, session) in running.iter().enumerate() {
            session.send(answer(&n.to_string()));
            app.expect(&answered(&n.to_string())).await;
        }
        let mut upload = granted(&mut gateway, &format!("{waiting} /waiting")).await;
        assert_eq!(gateway.connections(), connections + 1);
        let (received, ()) = tokio::join!(upload.take(body.len()), app.send(&body[sent..]));
        assert!(received == body);
        upload.send(answer("done"));
        app.expect(&answered("done")).await;
        app.leave().await;
    }
}

#[tokio::test]
async fn connect_waits_until_earlier_responses_are_written() {
    let mut gateway = Gateway::start(LONG).await;
    for cut in CUTS {
        let lab = patient(gateway.address);
        let mut app = App::with_cut(&lab, cut).await;
        app.send(get("/first")).await;
        let first = granted(&mut gateway, "GET /first").await;
        first.send("HTTP/1.1 200 OK\r\nDate: now\r\nContent-Length: 8\r\n\r\n1234");
        app.expect("HTTP/1.1 200 OK\r\nDate: now\r\nContent-Length: 8\r\nConnection: keep-alive\r\n\r\n1234").await;
        let before = gateway.connections();
        app.send("CONNECT tunnel.test:443 HTTP/1.1\r\nHost: tunnel.test\r\n\r\noptimistic-").await;
        app.quiet().await;
        assert_eq!(gateway.connections(), before, "状态行不能插进还没写完的响应");
        app.send("data").await;
        first.send("5678");
        app.expect("5678").await;
        let mut tunnel = gateway.next().await;
        assert_eq!((&tunnel.target.host[..], tunnel.target.port), ("tunnel.test", 443));
        tunnel.grant();
        app.expect("HTTP/1.1 200 Connection Established\r\n\r\n").await;
        assert_eq!(text(&tunnel.take(15).await), "optimistic-data");
        app.leave().await;
        tunnel.cancelled().await;
    }
}

/// 响应已收全，但写给应用时超时。即便上游仍在收尾，也不能把名额交给后面的请求。
/// macOS 会持续扩大缓冲，无法让这么短的响应写不出去。
#[cfg(not(target_os = "macos"))]
#[tokio::test]
async fn a_failed_write_never_starts_a_waiting_request() {
    let mut gateway = Gateway::start(LONG).await;
    for (method, queued) in [
        ("GET", "CONNECT queued.test:443 HTTP/1.1\r\n\r\nearly".to_owned()),
        ("GET", request("PUT", "/queued", "")),
        ("POST", get("/queued")),
    ] {
        let before = gateway.connections();
        let lab = TestEntry::with(gateway.address, TOKEN, None, LONG, Duration::from_millis(50));
        let mut app = App::blocked(&lab).await;
        app.send(request(method, "/first", "") + &queued).await;
        let first = granted(&mut gateway, &format!("{method} /first")).await;
        // 等到入口开始排空隧道，出口暂不回 END。
        first.send(answer("first"));
        assert_eq!(soon(first.tunnel.read()).await, Ok(None));
        tokio::select! {
            next = gateway.next() => panic!("前一条响应未写完就访问了 {}", next.target),
            () = app.until_reset() => {}
        }
        app.released().await;
        assert_eq!(gateway.connections(), before + 1);
    }
}

/// 应用暂时不读响应时，排在后面的请求和 CONNECT 不能与它相互等待。
#[tokio::test]
async fn a_blocked_response_does_not_hold_up_the_queue() {
    let mut gateway = Gateway::start(LONG).await;
    let lab = patient(gateway.address);
    let mut app = App::open(&lab).await;
    let (large, upload) = (pattern(12 << 20), pattern(300_000));
    app.send(get("/large")).await;
    let first = granted(&mut gateway, "GET /large").await;
    first.send(format!("HTTP/1.1 200 OK\r\nDate: now\r\nContent-Length: {}\r\n\r\n", large.len()));
    first.send(&large);
    // 第一条响应已经写不动，后面的请求仍能建链、上传并得到响应。
    app.send(request("GET", "/second", &format!("Content-Length: {}\r\n", upload.len()))).await;
    app.send(&upload).await;
    let mut second = granted(&mut gateway, "GET /second").await;
    assert!(second.take(upload.len()).await == upload);
    second.send(answer("second"));
    app.send("CONNECT echo.test:7 HTTP/1.1\r\n\r\nafter").await;
    app.expect(&format!(
        "HTTP/1.1 200 OK\r\nDate: now\r\nContent-Length: {}\r\nConnection: keep-alive\r\n\r\n",
        large.len()
    ))
    .await;
    assert!(app.take(large.len()).await == large);
    app.expect(&answered("second")).await;
    let mut tunnel = gateway.next().await;
    tunnel.grant();
    assert_eq!(tunnel.take(5).await, b"after");
    app.expect("HTTP/1.1 200 Connection Established\r\n\r\n").await;
    app.leave().await;
}

/// 等待前面响应的内容不能无限占用内存，前面的响应再慢也不能让它超时。
#[tokio::test]
async fn a_finished_response_waits_for_a_slow_one_in_front() {
    let (heartbeat, stall) = (Duration::from_secs(3), Duration::from_millis(2_400));
    let mut gateway = Gateway::start(heartbeat).await;
    // 心跳期限短于等待时间：停读的隧道不能被误判为断开。
    let inbound = json!({
        "connectTimeoutMs": millis(LONG), "stallTimeoutMs": millis(stall), "heartbeatTimeoutMs": millis(heartbeat),
    });
    let plan = plan(gateway.address, json!({"inbound": inbound}));
    let lab = TestEntry::over(router(plan, TOKEN, Resolver::new(Duration::ZERO)), None, true);
    let mut app = App::open(&lab).await;
    let large = pattern(16 << 20);
    app.send(get("/slow") + &get("/large") + &get("/small") + "CONNECT echo.test:7 HTTP/1.1\r\n\r\nearly").await;
    let slow = granted(&mut gateway, "GET /slow").await;
    let second = granted(&mut gateway, "GET /large").await;
    let third = granted(&mut gateway, "GET /small").await;
    second.send(format!("HTTP/1.1 200 OK\r\nDate: now\r\nContent-Length: {}\r\n\r\n", large.len()));
    second.send(&large);
    third.send(answer("small"));
    // 响应头也可以分段慢慢到达，每一段都算进展。
    let head = "HTTP/1.1 200 OK\r\nDate: now\r\nContent-Length: 5\r\nX-Slow: ";
    slow.send(head);
    for _ in 0..12 {
        tokio::time::sleep(stall / 6).await;
        slow.send("a");
    }
    assert!(second.tunnel.congested(), "排队的响应应当停读上游");
    slow.send("\r\n\r\nabcde");
    app.until("\r\n\r\nabcde").await;
    app.until("\r\n\r\n").await;
    assert!(app.take(large.len()).await == large);
    app.expect(&answered("small")).await;
    let mut tunnel = gateway.next().await;
    tunnel.grant();
    assert_eq!(tunnel.take(5).await, b"early");
    app.expect("HTTP/1.1 200 Connection Established\r\n\r\n").await;
    app.leave().await;
}

/// 入口自己的应答也要排队，之后的请求不再处理。
#[tokio::test]
async fn refusals_are_answered_in_turn_and_end_the_connection() {
    let mut gateway = Gateway::start(LONG).await;
    for cut in CUTS {
        for (bad, reply, code) in [
            ("GET /relative HTTP/1.1\r\nHost: h\r\n\r\n", "400 Bad Request", Some("ERR_HTTP_TARGET")),
            ("GET https://h.test/ HTTP/1.1\r\nHost: h\r\n\r\n", "400 Bad Request", Some("ERR_HTTP_TARGET")),
            ("OPTIONS * HTTP/1.1\r\nHost: h\r\n\r\n", "400 Bad Request", Some("ERR_HTTP_TARGET")),
            ("GET http://h.test/ HTTP/1.1\r\n\r\n", "400 Bad Request", None),
            ("GET http://h.test/ HTTP/1.1\r\nHost: h\r\nExpect: something\r\n\r\n", "417 Expectation Failed", None),
        ] {
            let mut lab = patient(gateway.address);
            let mut app = App::with_cut(&lab, cut).await;
            app.send(get("/first") + bad + &get("/never")).await;
            let first = granted(&mut gateway, "GET /first").await;
            let connections = gateway.connections();
            app.quiet().await;
            // 连接已经确定要关闭，之后的内容不再解析，也就不会打断前面的响应。
            app.send("\0").await;
            app.quiet().await;
            first.send(answer("first"));
            app.expect(&answered("first")).await;
            app.expect(&refusal(reply)).await;
            app.ends(Ended::Fin).await;
            app.released().await;
            assert_eq!(gateway.connections(), connections, "{bad}");
            let events = lab.events_until("tunnel.closed").await;
            let rejected: Vec<_> = events.iter().filter(|event| event["kind"] == "client.rejected").collect();
            assert_eq!(rejected.len(), usize::from(code.is_some()));
            assert_eq!(events.len(), 2 + rejected.len(), "不再开始的请求不产生事件：{events:?}");
            for event in rejected {
                assert_eq!((event["code"].as_str(), &event["protocol"]), (code, &"HTTP".into()));
            }
        }
    }
}

#[tokio::test]
async fn a_refused_target_does_not_disturb_the_response_before_it() {
    let mut gateway = Gateway::start(LONG).await;
    for (status, reply) in [(5, "502 Bad Gateway"), (6, "504 Gateway Timeout")] {
        let lab = patient(gateway.address);
        let mut app = App::open(&lab).await;
        app.send(get("/first") + &get("/refused") + &get("/third")).await;
        let first = granted(&mut gateway, "GET /first").await;
        let second = gateway.to("/refused").await;
        let third = granted(&mut gateway, "GET /third").await;
        second.refuse(status).await;
        // 第三条不会再得到应答，立即取消。
        third.cancelled().await;
        app.quiet().await;
        first.send(answer("first"));
        app.expect(&answered("first")).await;
        app.expect(&refusal(reply)).await;
        app.ends(Ended::Fin).await;
        app.released().await;
    }
}

#[tokio::test]
async fn nothing_is_read_after_a_request_that_asks_to_close() {
    let mut gateway = Gateway::start(LONG).await;
    for cut in CUTS {
        for close in ["Connection: close\r\n", "Proxy-Connection: close\r\n"] {
            let mut lab = patient(gateway.address);
            let mut app = App::with_cut(&lab, cut).await;
            app.send(request("GET", "/last", close) + &get("/ignored")).await;
            let session = granted(&mut gateway, "GET /last").await;
            let connections = gateway.connections();
            app.quiet().await;
            session.reply(answer("last")).await;
            app.expect(&answered_last("last")).await;
            app.ends(Ended::Fin).await;
            app.released().await;
            assert_eq!(gateway.connections(), connections);
            // 主动关闭连接是正常结束，不是取消。
            assert_eq!(lab.events_until("tunnel.closed").await.len(), 2);
        }
    }
}

/// HTTP/1.0 响应没有长度时只能靠关闭定界，排在后面的请求不会再得到应答，随即取消。
#[tokio::test]
async fn a_response_delimited_by_close_is_the_last_one() {
    let mut gateway = Gateway::start(LONG).await;
    let mut lab = patient(gateway.address);
    let mut app = App::open(&lab).await;
    let old = |path: &str| format!("GET http://{}{path} HTTP/1.0\r\nConnection: keep-alive\r\n\r\n", host(path));
    app.send(old("/first") + &old("/second") + &old("/third")).await;
    let first = granted(&mut gateway, "GET /first").await;
    let second = granted(&mut gateway, "GET /second").await;
    let third = granted(&mut gateway, "GET /third").await;
    second.reply("HTTP/1.0 200 OK\r\nDate: now\r\n\r\nuntil close").await;
    third.cancelled().await;
    app.quiet().await;
    first.reply(answer("first")).await;
    app.expect(&answered("first")).await;
    app.expect("HTTP/1.1 200 OK\r\nDate: now\r\nConnection: close\r\n\r\nuntil close").await;
    app.ends(Ended::Fin).await;
    app.released().await;
    let mut endings = Vec::new();
    while endings.len() < 3 {
        let event = lab.event().await;
        if event["kind"] != "tunnel.opened" {
            endings.push((event["kind"].as_str().unwrap().to_owned(), event["code"].as_str().map(str::to_owned)));
        }
    }
    endings.sort();
    let closed = ("tunnel.closed".to_owned(), None);
    assert_eq!(endings, [closed.clone(), closed, ("tunnel.interrupted".into(), Some("ABORT_ERR".into()))]);
}

/// 应用发完全部请求后只结束写侧，仍要得到所有响应。
#[tokio::test]
async fn a_half_closed_pipeline_is_answered_completely() {
    let mut gateway = Gateway::start(LONG).await;
    for cut in CUTS {
        let lab = patient(gateway.address);
        let mut app = App::with_cut(&lab, cut).await;
        app.send(get("/first") + &request("PUT", "/second", "Content-Length: 4\r\n") + "body").await;
        app.finish().await;
        granted(&mut gateway, "GET /first").await.reply(answer("first")).await;
        app.expect(&answered("first")).await;
        let mut second = granted(&mut gateway, "PUT /second").await;
        assert_eq!(second.take(4).await, b"body");
        second.reply(answer("second")).await;
        app.expect(&answered("second")).await;
        app.ends(Ended::Fin).await;
        app.released().await;
    }
}

/// 100 Continue 属于后一条请求，不能抢在前一条响应之前。
#[tokio::test]
async fn an_invitation_to_upload_waits_for_its_turn() {
    let mut gateway = Gateway::start(LONG).await;
    for cut in CUTS {
        for method in ["POST", "GET"] {
            let lab = patient(gateway.address);
            let mut app = App::with_cut(&lab, cut).await;
            app.send(
                get("/slow") + &request(method, "/upload", "Expect: 100-continue\r\nTransfer-Encoding: chunked\r\n"),
            )
            .await;
            let slow = granted(&mut gateway, "GET /slow").await;
            app.quiet().await;
            slow.send(answer("slow"));
            app.expect(&answered("slow")).await;
            app.expect("HTTP/1.1 100 Continue\r\n\r\n").await;
            app.send("4\r\nbody\r\n0\r\n\r\n").await;
            let mut upload = granted(&mut gateway, &format!("{method} /upload")).await;
            upload.until("\r\n0\r\n\r\n").await;
            upload.send(answer("stored"));
            app.expect(&answered("stored")).await;
            app.leave().await;
        }
    }
}

/// 只有还在等邀请的上传才能暂停计时；正文已发或根本没有正文时，静默源站仍然会超时。
#[tokio::test]
async fn a_queued_invitation_only_pauses_the_wait_for_the_first_body_bytes() {
    let mut gateway = Gateway::start(LONG).await;
    let stall = Duration::from_secs(3);
    let cases = [(4, "", false), (4, "", true), (4, "bo", false), (4, "body", false), (0, "", false)];
    for (length, early, streaming) in cases {
        let before = gateway.connections();
        let lab = TestEntry::with(gateway.address, TOKEN, None, LONG, stall);
        let mut app = App::open(&lab).await;
        let fields = format!("Expect: 100-continue\r\nContent-Length: {length}\r\n");
        app.send(get("/slow") + &request("GET", "/upload", &fields) + early).await;
        let slow = granted(&mut gateway, "GET /slow").await;
        let mut upload = granted(&mut gateway, "GET /upload").await;
        assert_eq!(upload.take(early.len()).await, early.as_bytes());
        let detail = "HTTP/1.1 422 Unprocessable Content\r\nDate: now\r\nContent-Length: 8\r\n";
        if streaming {
            upload.send(format!("{detail}\r\nbad:"));
        }
        slow.send("HTTP/1.1 200 OK\r\nDate: now\r\nContent-Length: 3\r\n\r\n");
        app.expect("HTTP/1.1 200 OK\r\nDate: now\r\nContent-Length: 3\r\nConnection: keep-alive\r\n\r\n").await;
        for _ in 0..2 {
            tokio::time::pause();
            tokio::time::advance(stall * 2 / 3).await;
            tokio::time::resume();
            slow.send("x");
            app.expect("x").await;
        }
        let waiting = length > 0 && early.is_empty();
        if !waiting {
            upload.cancelled().await;
        }
        slow.send("x");
        app.expect("xHTTP/1.1 100 Continue\r\n\r\n").await;
        if waiting {
            if streaming {
                app.expect(&format!("{detail}Connection: keep-alive\r\n\r\nbad:")).await;
            }
            app.quiet().await;
            app.send("body").await;
            assert_eq!(upload.take(4).await, b"body");
            if streaming {
                upload.reply("body").await;
                app.expect("body").await;
            } else {
                upload.reply(answer("stored")).await;
                app.expect(&answered("stored")).await;
            }
            app.leave().await;
        } else {
            app.expect(&refusal("504 Gateway Timeout")).await;
            app.ends(Ended::Fin).await;
            app.released().await;
        }
        assert_eq!(gateway.connections(), before + 2);
    }
}
