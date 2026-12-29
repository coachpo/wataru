//! HTTP 代理的正常转发：逐请求选路、报文重建与 CONNECT。

#[path = "support/lab.rs"]
mod lab;
#[path = "support/http.rs"]
mod support;

use lab::*;
use std::{
    fmt::Write,
    time::{Duration, Instant},
};
use support::*;

#[tokio::test]
async fn each_request_on_a_connection_goes_to_its_own_target() {
    let exit = TestExit::start(|_| {}).await;
    for cut in CUTS {
        let lab = patient(exit.address);
        let (a, b) = (Origin::start().await, Origin::start().await);
        let mut app = App::with_cut(&lab, cut).await;

        app.send(a.get("/first")).await;
        let (mut site, head) = a.request().await;
        let host = format!("127.0.0.1:{}", a.port);
        assert_eq!(head, format!("GET http://{host}/first HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n"));
        site.send(answer("from A")).await;
        app.expect(&answered("from A")).await;

        let (url, body) = (b.url("/private?x=%2F"), "body-only-for-B");
        app.send(format!(
            "POST {url} HTTP/1.1\r\nHost: spoofed\r\nAuthorization: Bearer only-for-B\r\nProxy-Connection: keep-alive\r\n\
            Proxy-Authorization: Basic local\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        ))
        .await;
        let (mut site, head) = b.request().await;
        assert_eq!(
            head,
            format!(
                "POST {url} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nAuthorization: Bearer only-for-B\r\n\
                Content-Length: {}\r\nConnection: close\r\n\r\n",
                b.port,
                body.len()
            )
        );
        site.expect(body).await;
        site.send(answer("from B")).await;
        app.expect(&answered("from B")).await;

        app.send(a.get("/third")).await;
        let (mut site, head) = a.request().await;
        assert!(head.starts_with(&format!("GET http://{host}/third HTTP/1.1\r\n")));
        assert!(!head.contains("only-for-B"));
        site.send(answer("")).await;
        app.expect(&answered("")).await;
        a.untouched().await;
        b.untouched().await;
        app.leave().await;
    }
}

#[tokio::test]
async fn chunked_uploads_and_trailers_do_not_swallow_the_next_request() {
    let exit = TestExit::start(|_| {}).await;
    for cut in CUTS {
        for method in ["DELETE", "GET"] {
            let lab = patient(exit.address);
            let (a, b) = (Origin::start().await, Origin::start().await);
            let mut app = App::with_cut(&lab, cut).await;
            let upload = format!(
                "{method} {} HTTP/1.1\r\nHost: h\r\nTransfer-Encoding: chunked\r\nTrailer: X-End\r\n\r\n\
                5;ignored=\"x\"\r\nhello\r\n06\r\n world\r\n0\r\nX-End: declared\r\nX-Extra: undeclared\r\n\r\n",
                a.url("/chunked")
            );
            app.send(upload + &b.get("/after")).await;

            let (mut site, head) = a.request().await;
            assert!(head.contains("\r\nTransfer-Encoding: chunked\r\nTrailer: X-End\r\n"), "{head}");
            let mut body = String::new();
            let trailers = loop {
                let size = site.until("\r\n").await;
                let size = usize::from_str_radix(size.trim_end(), 16).unwrap();
                if size == 0 {
                    break site.until("\r\n\r\n").await;
                }
                body += &text(&site.take(size).await);
                site.expect("\r\n").await;
            };
            assert_eq!((&body[..], &trailers[..]), ("hello world", "X-End: declared\r\nX-Extra: undeclared\r\n\r\n"));
            site.cut = cut;
            site.send(
                "HTTP/1.1 200 OK\r\nDate: now\r\nTransfer-Encoding: chunked\r\n\r\n4\r\ndone\r\n0\r\nX-Sum: 1\r\n\r\n",
            )
            .await;
            app.until("\r\nTransfer-Encoding: chunked\r\nConnection: keep-alive\r\n\r\n").await;
            // 客户端没有声明 TE，源站也没有声明 Trailer，尾部仍然交付。
            let rest = app.until("X-Sum: 1\r\n\r\n").await;
            assert_eq!(rest.chars().filter(|c| "done".contains(*c)).collect::<String>(), "done");
            assert!(rest.ends_with("\r\n0\r\nX-Sum: 1\r\n\r\n"), "{rest}");

            let (mut site, head) = b.request().await;
            assert!(head.starts_with(&format!("GET {} HTTP/1.1\r\n", b.url("/after"))));
            site.send(answer("after")).await;
            app.expect(&answered("after")).await;
            app.leave().await;
        }
    }
}

#[tokio::test]
async fn a_large_body_right_behind_the_head_is_not_limited() {
    let exit = TestExit::start(|_| {}).await;
    let lab = patient(exit.address);
    let origin = Origin::start().await;
    let mut app = App::open(&lab).await;
    let body = pattern(1 << 20);
    let head = format!("POST {} HTTP/1.1\r\nHost: h\r\nContent-Length: {}\r\n\r\n", origin.url("/"), body.len());
    let sending = async {
        app.send([head.as_bytes(), &body].concat()).await;
        // 请求已经完整，只结束写侧不影响响应。
        app.finish().await;
        let (received, ended) = app.rest().await;
        assert!(received.ends_with(&body), "响应正文应与上传一致");
        assert_eq!(ended, Ended::Fin);
    };
    let echoing = async {
        let (mut site, _) = origin.request().await;
        let received = site.take(body.len()).await;
        assert!(received == body);
        site.send(format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", body.len())).await;
        site.send(received).await;
    };
    tokio::join!(sending, echoing);
    app.released().await;
}

#[tokio::test]
async fn ipv6_literals_are_dialed_without_brackets() {
    let origin = match Origin::bind("[::1]:0").await {
        Ok(origin) => origin,
        Err(error) => return eprintln!("本机没有 IPv6 回环，跳过：{error}"),
    };
    let exit = TestExit::start(|_| {}).await;
    let lab = patient(exit.address);
    let mut app = App::open(&lab).await;
    app.send(format!("GET http://[0:0:0:0:0:0:0:1]:{}/v6 HTTP/1.1\r\nHost: h\r\n\r\n", origin.port)).await;
    let (mut site, head) = origin.request().await;
    assert!(head.contains(&format!("\r\nHost: [::1]:{}\r\n", origin.port)), "{head}");
    site.send(answer("v6")).await;
    app.expect(&answered("v6")).await;
    app.leave().await;
}

#[tokio::test]
async fn names_are_normalized_before_they_leave() {
    let mut gateway = Gateway::start(LONG).await;
    let lab = patient(gateway.address);
    for (written, host, port, authority) in [
        ("Example.TEST:80", "example.test", 80, "example.test"),
        ("u:p@HOST.test.:81", "host.test.", 81, "host.test.:81"),
        ("0x7f000001", "127.0.0.1", 80, "127.0.0.1"),
        ("[::ffff:127.0.0.1]", "::ffff:7f00:1", 80, "[::ffff:7f00:1]"),
    ] {
        let mut app = App::open(&lab).await;
        app.send(format!("GET http://{written}//a/../%2F HTTP/1.1\r\nHost: other\r\n\r\n")).await;
        let mut session = gateway.next().await;
        assert_eq!((&session.target.host[..], session.target.port), (host, port));
        session.grant();
        let head = session.until("\r\n\r\n").await;
        // 请求目标原样转发，不做任何规范化。
        assert!(
            head.starts_with(&format!("GET http://{written}//a/../%2F HTTP/1.1\r\nHost: {authority}\r\n")),
            "{head}"
        );
        app.leave().await;
        session.cancelled().await;
    }
}

#[tokio::test]
async fn thousands_of_fields_and_large_cookies_pass_through() {
    let exit = TestExit::start(|_| {}).await;
    let lab = patient(exit.address);
    let origin = Origin::start().await;
    let mut app = App::open(&lab).await;
    let many = (0..2_100).fold(String::new(), |mut many, index| {
        write!(many, "x{index}: x\r\n").unwrap();
        many
    });
    app.send(format!("GET {} HTTP/1.1\r\nHost: h\r\n{many}X-Tail: request\r\n\r\n", origin.url("/"))).await;
    let (mut site, head) = origin.request().await;
    assert!(head.contains(&format!("{many}X-Tail: request\r\n")));
    let cookie = format!("Set-Cookie: session={}\r\n", "x".repeat(20 * 1024));
    site.send(format!("HTTP/1.1 200 OK\r\n{many}{cookie}X-Tail: response\r\nContent-Length: 2\r\n\r\nok")).await;
    let head = app.until("\r\n\r\n").await;
    assert!(head.contains(&format!("{many}{cookie}X-Tail: response\r\n")));
    app.expect("ok").await;
    app.leave().await;
}

/// 每收到一段就写给应用，不等后面的内容。
#[tokio::test]
async fn streamed_parts_arrive_one_by_one() {
    let exit = TestExit::start(|_| {}).await;
    let lab = patient(exit.address);
    let origin = Origin::start().await;
    for (head, wrap) in [
        ("Transfer-Encoding: chunked\r\n", true),
        ("Content-Length: 12\r\n", false),
        // 靠关闭定界的响应改用分块，连接可以继续使用。
        ("", true),
    ] {
        let mut app = App::open(&lab).await;
        app.send(origin.get("/events")).await;
        let (mut site, _) = origin.request().await;
        let chunked = head.starts_with("Transfer");
        site.send(format!("HTTP/1.1 200 OK\r\n{head}\r\n")).await;
        let received = app.until("\r\n\r\n").await;
        assert_eq!(received.contains("\r\nTransfer-Encoding: chunked\r\n"), wrap);
        for part in ["one.", "two.", "six."] {
            site.send(if chunked { format!("4\r\n{part}\r\n") } else { part.to_owned() }).await;
            app.expect(&if wrap { format!("4\r\n{part}\r\n") } else { part.to_owned() }).await;
        }
        if chunked {
            site.send("0\r\n\r\n").await;
        }
        drop(site);
        if wrap {
            app.expect("0\r\n\r\n").await;
        }
        app.send(origin.get("/again")).await;
        origin.request().await.0.send(answer("again")).await;
        app.expect(&answered("again")).await;
        app.leave().await;
    }
}

#[tokio::test]
async fn old_clients_get_a_body_they_can_delimit() {
    let exit = TestExit::start(|_| {}).await;
    for cut in CUTS {
        let lab = patient(exit.address);
        let origin = Origin::start().await;
        // 不带 Host 也不要求保持连接。
        for (framing, body) in [
            ("Content-Length: 4\r\n", "body"),
            ("Transfer-Encoding: chunked\r\n", "2\r\nbo\r\n2\r\ndy\r\n0\r\n\r\n"),
            ("", "body"),
        ] {
            let mut app = App::with_cut(&lab, cut).await;
            app.send(format!("GET {} HTTP/1.0\r\n\r\n", origin.url("/"))).await;
            let mut site = origin.next_cut(cut).await;
            site.until("\r\n\r\n").await;
            site.send(format!("HTTP/1.1 200 OK\r\n{framing}\r\n{body}")).await;
            drop(site);
            let head = app.until("\r\n\r\n").await;
            assert!(head.contains("\r\nConnection: close\r\n") && !head.contains("Transfer-Encoding"), "{head}");
            let (received, ended) = app.rest().await;
            assert_eq!((&text(&received)[..], ended), ("body", Ended::Fin));
            app.released().await;
        }
        // 声明保持连接并且响应有长度时可以复用。
        let mut app = App::with_cut(&lab, cut).await;
        for body in ["one", "two"] {
            app.send(format!("GET {} HTTP/1.0\r\nConnection: keep-alive\r\n\r\n", origin.url("/"))).await;
            origin.request().await.0.send(answer(body)).await;
            app.expect(&answered(body)).await;
        }
        app.leave().await;
    }
}

#[tokio::test]
async fn responses_without_a_body_leave_the_connection_aligned() {
    let exit = TestExit::start(|_| {}).await;
    let lab = patient(exit.address);
    let origin = Origin::start().await;
    let mut app = App::open(&lab).await;
    for (method, response, kept) in [
        ("HEAD", "200 OK\r\nDate: now\r\nContent-Length: 100\r\n\r\n", "Content-Length: 100\r\n"),
        ("HEAD", "200 OK\r\nDate: now\r\nTransfer-Encoding: chunked\r\n\r\n", "Transfer-Encoding: chunked\r\n"),
        // 源站不该给 HEAD 发送正文，多出来的内容丢弃。
        ("HEAD", "200 OK\r\nDate: now\r\nContent-Length: 4\r\n\r\nbody", "Content-Length: 4\r\n"),
        ("GET", "204 No Content\r\nDate: now\r\n\r\n", ""),
        ("GET", "304 Not Modified\r\nDate: now\r\nContent-Length: 100\r\n\r\n", "Content-Length: 100\r\n"),
        ("GET", "304 Not Modified\r\nDate: now\r\nTransfer-Encoding: chunked\r\n\r\n", ""),
    ] {
        app.send(format!("{method} {} HTTP/1.1\r\nHost: h\r\n\r\n", origin.url("/"))).await;
        origin.request().await.0.send(format!("HTTP/1.1 {response}")).await;
        let line = response.split("\r\n").next().unwrap();
        app.expect(&format!("HTTP/1.1 {line}\r\nDate: now\r\n{kept}Connection: keep-alive\r\n\r\n")).await;
    }
    app.leave().await;
}

#[tokio::test]
async fn waiting_uploads_are_invited_before_the_origin_answers() {
    let exit = TestExit::start(|_| {}).await;
    for cut in CUTS {
        let lab = patient(exit.address);
        let origin = Origin::start().await;
        let mut app = App::with_cut(&lab, cut).await;
        let head = format!(
            "POST {} HTTP/1.1\r\nHost: h\r\nExpect: 100-continue\r\nContent-Length: 6\r\n\r\n",
            origin.url("/upload")
        );
        app.send(head).await;
        app.expect("HTTP/1.1 100 Continue\r\n\r\n").await;
        app.send("upload").await;
        let mut site = origin.next_cut(cut).await;
        site.until("\r\nExpect: 100-continue\r\n").await;
        site.until("\r\n\r\n").await;
        site.expect("upload").await;
        // 源站自己的临时响应不再转发，应用只看到一次。
        site.send("HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 103 Early Hints\r\nLink: x\r\n\r\n").await;
        site.send(answer("stored")).await;
        app.expect(&answered("stored")).await;
        app.leave().await;
    }
}

#[tokio::test]
async fn protocol_upgrades_are_answered_as_ordinary_requests() {
    let exit = TestExit::start(|_| {}).await;
    let lab = patient(exit.address);
    let origin = Origin::start().await;
    let mut app = App::open(&lab).await;
    let upgrade =
        format!("GET {} HTTP/1.1\r\nHost: h\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n\r\n", origin.url("/ws"));
    app.send(upgrade + &origin.get("/next")).await;
    // 两条请求并行转发，到达源站的先后不固定。
    let mut arrived = [origin.request().await, origin.request().await];
    arrived.sort_by_key(|(_, head)| !head.starts_with(&format!("GET {} ", origin.url("/ws"))));
    let [(mut first, head), (mut second, _)] = arrived;
    assert!(!head.contains("pgrade"), "{head}");
    first.send(answer("plain")).await;
    second.send(answer("next")).await;
    app.expect(&answered("plain")).await;
    app.expect(&answered("next")).await;

    // 源站无权切换协议。
    app.send(origin.get("/switch")).await;
    let (mut site, _) = origin.request().await;
    site.send("HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\n\r\n").await;
    app.expect(&refusal("502 Bad Gateway")).await;
    app.ends(Ended::Fin).await;
    app.released().await;
}

#[tokio::test]
async fn connect_carries_bytes_that_arrive_before_the_target_answers() {
    let mut gateway = Gateway::start(LONG).await;
    for cut in CUTS {
        let lab = patient(gateway.address);
        let mut app = App::with_cut(&lab, cut).await;
        // Content-Length 对 CONNECT 没有意义，之后的字节都属于隧道。
        app.send("CONNECT Target.TEST HTTP/1.1\r\nHost: target.test\r\nContent-Length: 3\r\n\r\nfirst-").await;
        let mut session = gateway.next().await;
        assert_eq!((&session.target.host[..], session.target.port), ("Target.TEST", 443));
        app.send("later").await;
        app.quiet().await;
        session.send([&[0][..], b"greeting"].concat());
        session.tunnel.monitor();
        // 状态行之后的第一个字节就是隧道数据。
        app.expect("HTTP/1.1 200 Connection Established\r\n\r\ngreeting").await;
        assert_eq!(text(&session.take(11).await), "first-later");
        app.finish().await;
        assert_eq!(soon(session.tunnel.read()).await, Ok(None));
        session.send("tail");
        session.settled().await;
        let (tail, ended) = app.rest().await;
        assert_eq!((&text(&tail)[..], ended), ("tail", Ended::Fin));
        app.released().await;
    }
}

/// 一条连接在普通请求之后仍可以改作隧道。
#[tokio::test]
async fn connect_follows_ordinary_requests_on_the_same_connection() {
    let exit = TestExit::start(|_| {}).await;
    let lab = patient(exit.address);
    let origin = Origin::start().await;
    let mut app = App::open(&lab).await;
    app.send(origin.get("/")).await;
    origin.request().await.0.send(answer("ok")).await;
    app.expect(&answered("ok")).await;
    app.send(format!("CONNECT 127.0.0.1:{} HTTP/1.0\r\n\r\n", origin.port)).await;
    let mut site = origin.next().await;
    app.expect("HTTP/1.1 200 Connection Established\r\n\r\n").await;
    app.send("GET / HTTP/1.1\r\n\r\n").await;
    site.expect("GET / HTTP/1.1\r\n\r\n").await;
    site.send("raw bytes").await;
    drop(site);
    let (received, ended) = app.rest().await;
    assert_eq!((&text(&received)[..], ended), ("raw bytes", Ended::Fin));
    app.released().await;
    exit.drained().await;
}

/// 不带 `check` 的业务请求完成后，出口的名额也要很快释放，即使源站不肯关闭。
#[tokio::test]
async fn upstreams_are_released_as_soon_as_the_response_is_complete() {
    let exit = TestExit::start(|_| {}).await;
    let lab = patient(exit.address);
    let origin = Origin::start().await;
    let mut app = App::open(&lab).await;
    // 随后关闭的源站看到正常结束。
    app.send(origin.get("/closing")).await;
    let (mut site, _) = origin.request().await;
    site.send(answer("ok")).await;
    app.expect(&answered("ok")).await;
    site.ends(Ended::Fin).await;
    drop(site);
    exit.drained().await;
    // 不关闭的源站只多等片刻，不会一直占着隧道。
    app.send(origin.get("/lingering")).await;
    let (mut lingering, _) = origin.request().await;
    lingering.send(answer("ok")).await;
    app.expect(&answered("ok")).await;
    let answered_at = Instant::now();
    exit.drained().await;
    assert!(answered_at.elapsed() < Duration::from_millis(1_500), "{:?}", answered_at.elapsed());
    drop(lingering);
    app.leave().await;
}

/// 源站应答之后不肯关闭连接，下一条独占的请求也不用等它。
#[tokio::test]
async fn lingering_origins_do_not_delay_the_next_request() {
    let lab = direct();
    let origin = Origin::start().await;
    let mut app = App::open(&lab).await;
    let started = Instant::now();
    let mut lingering = Vec::new();
    for _ in 0..60 {
        app.send(format!("PUT {} HTTP/1.1\r\nHost: h\r\nContent-Length: 0\r\n\r\n", origin.url("/"))).await;
        let (mut site, _) = origin.request().await;
        site.send(answer("ok")).await;
        app.expect(&answered("ok")).await;
        lingering.push(site);
    }
    // 逐条等待上一条的上游释放，至少需要六秒。
    assert!(started.elapsed() < Duration::from_secs(5), "{:?}", started.elapsed());
    app.leave().await;
}

/// 直连的请求不经过出口，报文、截断的判断和应答与经过隧道时相同。
#[tokio::test]
async fn direct_origins_are_served_like_tunnelled_ones() {
    for cut in CUTS {
        let mut lab = direct();
        let origin = Origin::start().await;
        let mut app = App::with_cut(&lab, cut).await;
        let body = pattern(1 << 20);
        app.send(format!("PUT {} HTTP/1.1\r\nHost: x\r\nContent-Length: {}\r\n\r\n", origin.url("/a"), body.len()))
            .await;
        let (mut site, head) = origin.request().await;
        assert!(head.contains(&format!("\r\nHost: 127.0.0.1:{}\r\n", origin.port)), "{head}");
        let (received, ()) = tokio::join!(site.take(body.len()), app.send(&body));
        assert!(received == body);
        site.send(answer("stored")).await;
        app.expect(&answered("stored")).await;
        // 响应收全后结束自己的方向，不等源站关闭。
        site.ends(Ended::Fin).await;
        let events = lab.events_until("tunnel.closed").await;
        assert_eq!((&events[0]["message"], &events[0]["action"]), (&"已直连".into(), &"direct".into()));

        // FIN 是靠关闭定界的响应的结尾，复位不是。
        for whole in [true, false] {
            app.send(origin.get("/b")).await;
            let (mut site, _) = origin.request().await;
            site.send("HTTP/1.0 200 OK\r\nDate: now\r\n\r\nbody").await;
            app.until("\r\nTransfer-Encoding: chunked\r\nConnection: keep-alive\r\n\r\n4\r\nbody\r\n").await;
            if whole {
                drop(site);
                app.expect("0\r\n\r\n").await;
                lab.events_until("tunnel.closed").await;
            } else {
                site.reset();
                app.ends(Ended::Reset).await;
                let events = lab.events_until("tunnel.interrupted").await;
                assert_eq!(events[1]["code"], "ERR_INCOMPLETE_RESPONSE");
            }
        }
        app.released().await;

        let mut app = App::with_cut(&lab, cut).await;
        app.send(format!("GET http://127.0.0.1:{}/ HTTP/1.1\r\nHost: h\r\n\r\n", unused_port().await)).await;
        app.expect(&refusal("502 Bad Gateway")).await;
        app.ends(Ended::Fin).await;
        app.released().await;
        let event = lab.event().await;
        assert_eq!((&event["code"], &event["stage"]), (&"ECONNREFUSED".into(), &"DIRECT".into()));
    }
}
