//! 普通请求与 CONNECT 产生的事件和计量。

#[path = "support/lab.rs"]
mod lab;
#[path = "support/http.rs"]
mod support;

use lab::*;
use serde_json::{Value, json};
use std::time::Duration;
use support::*;
use tokio::{
    io::{copy, copy_bidirectional},
    net::{TcpListener, TcpStream},
    time::{advance, pause, resume, timeout},
};

fn request(method: &str, extra: &str) -> String {
    format!("{method} http://h.test:8080/ HTTP/1.1\r\nHost: h\r\n{extra}\r\n")
}

/// 出口接通 `path` 对应的主机后读完请求头，返回它的长度。
async fn granted(gateway: &mut Gateway, path: &str) -> (Session, usize) {
    let mut session = gateway.to(path).await;
    session.grant();
    let head = session.until("\r\n\r\n").await;
    (session, head.len())
}

fn sample(lab: &TestEntry) -> Value {
    lab.entry.metrics.as_ref().unwrap().sample().into()
}

fn kinds(events: &[Value]) -> Vec<&str> {
    events.iter().map(|event| event["kind"].as_str().unwrap()).collect()
}

/// 此后一小段时间内没有新的事件。
async fn no_more_events(lab: &mut TestEntry) {
    let more = tokio::time::timeout(PAUSE, lab.events.recv::<Value>()).await;
    assert!(more.is_err(), "多余的事件：{more:?}");
}

#[tokio::test]
async fn every_request_is_counted_as_its_own_tunnel() {
    let mut gateway = Gateway::start(LONG).await;
    let mut lab = patient(gateway.address);
    let mut app = App::open(&lab).await;
    app.send(request("GET", "").repeat(2)).await;
    let (first, sent) = granted(&mut gateway, "/").await;
    let (second, _) = granted(&mut gateway, "/").await;
    let live = sample(&lab);
    let rows = live["tunnels"].as_array().unwrap();
    assert_eq!(rows.len(), 2);
    assert_ne!(rows[0]["tunnelID"], rows[1]["tunnelID"]);
    let (own, entry) = (app.stream.local_addr().unwrap().port(), app.stream.peer_addr().unwrap().port());
    for row in rows {
        assert_eq!((&row["protocol"], &row["host"], &row["port"]), (&"HTTP".into(), &"h.test".into(), &8080.into()));
        assert_eq!((&row["phase"], &row["upBytes"]), (&"forwarding".into(), &sent.into()));
        // 两条请求出自同一条应用连接。
        assert_eq!((&row["peerPort"], &row["localPort"]), (&own.into(), &entry.into()));
    }
    let response = answer("ok");
    first.reply(&response).await;
    second.reply(&response).await;
    app.expect(&answered("ok").repeat(2)).await;
    let mut events = lab.events_until("tunnel.closed").await;
    events.extend(lab.events_until("tunnel.closed").await);
    assert_eq!(events.len(), 4);
    let total = sample(&lab);
    assert_eq!((&total["activeCount"], &total["upBytes"]), (&0.into(), &(2 * sent).into()));
    assert_eq!(total["downBytes"], 2 * response.len());
    let ids = |rows: &Value| {
        let mut ids: Vec<_> = rows.as_array().unwrap().iter().map(|row| row["tunnelID"].to_string()).collect();
        ids.sort();
        ids
    };
    assert_eq!(ids(&total["recentClosed"]), ids(&live["tunnels"]));
    app.leave().await;
}

/// 响应已经收全但还没轮到写出时，这条请求仍算进行中；此时离开是取消，不是正常结束。
#[tokio::test]
async fn a_queued_response_keeps_its_row_until_it_is_written() {
    let mut gateway = Gateway::start(LONG).await;
    let mut lab = patient(gateway.address);
    let mut app = App::open(&lab).await;
    app.send(request("GET", "") + &request("GET", "").replace("h.test", &host("/queued"))).await;
    let (first, _) = granted(&mut gateway, "/").await;
    let (second, _) = granted(&mut gateway, "/queued").await;
    let response = answer("ok");
    second.reply(&response).await;
    app.quiet().await;
    let held = sample(&lab);
    assert_eq!(held["activeCount"], 2);
    let row = &held["tunnels"][1];
    assert_eq!((&row["downBytes"], &row["phase"]), (&response.len().into(), &"draining".into()));
    app.leave().await;
    first.cancelled().await;
    let mut events = lab.events_until("tunnel.interrupted").await;
    events.extend(lab.events_until("tunnel.interrupted").await);
    assert_eq!(kinds(&events), ["tunnel.opened", "tunnel.opened", "tunnel.interrupted", "tunnel.interrupted"]);
    for event in &events[2..] {
        assert_eq!((&event["code"], &event["message"]), (&"ABORT_ERR".into(), &"应用已取消请求".into()));
        assert_eq!((&event["level"], &event["stage"]), (&"WARN".into(), &"RESPONSE".into()));
    }
    let total = sample(&lab);
    assert_eq!((&total["activeCount"], &total["downBytes"]), (&0.into(), &response.len().into()));
    no_more_events(&mut lab).await;
}

#[tokio::test]
async fn leaving_an_idle_connection_is_not_a_rejection() {
    let mut gateway = Gateway::start(LONG).await;
    let mut lab = patient(gateway.address);
    let mut app = App::open(&lab).await;
    app.send(request("GET", "")).await;
    let (session, _) = granted(&mut gateway, "/").await;
    session.reply(answer("ok")).await;
    app.expect(&answered("ok")).await;
    assert_eq!(kinds(&lab.events_until("tunnel.closed").await), ["tunnel.opened", "tunnel.closed"]);
    app.leave().await;
    no_more_events(&mut lab).await;
}

/// 扣住入口发出的 END，直到调用方决定恢复上行或断开映射。
async fn delayed_close(hop: &TcpListener, gateway: &mut Gateway, path: &str, resume: impl Future<Output = bool>) {
    let (mut client, _) = soon(hop.accept()).await.unwrap();
    let mut exit = TcpStream::connect(gateway.address).await.unwrap();
    let (mut request_bytes, mut to_client) = client.split();
    let (mut response_bytes, mut to_exit) = exit.split();
    let through = async {
        let mut upload = std::pin::pin!(copy(&mut request_bytes, &mut to_exit));
        let (session, _) = tokio::select! {
            connected = granted(gateway, path) => connected,
            result = &mut upload => panic!("请求未发完就结束：{result:?}"),
        };
        // 暂停上行，确保入口收到完整正文与 END，但出口尚未收到对向 END。
        session.send(answer("ok"));
        session.tunnel.finish();
        if !resume.await {
            return false;
        }
        let (copied, ()) = tokio::join!(&mut upload, async {
            assert_eq!(soon(session.tunnel.read()).await, Ok(None));
            soon(session.tunnel.closed()).await.unwrap();
        });
        copied.unwrap();
        true
    };
    let (resumed, copied) = soon(async { tokio::join!(through, copy(&mut response_bytes, &mut to_client)) }).await;
    if resumed {
        copied.unwrap();
    }
}

/// 出口随响应立即结束，回程的 TLS 关闭仍须等入口的 END 走完一轮。
#[tokio::test]
async fn a_delayed_tls_close_after_the_response_is_not_an_interruption() {
    let mut gateway = Gateway::start(LONG).await;
    let hop = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut lab = patient(hop.local_addr().unwrap());
    let mut app = App::open(&lab).await;
    app.send(request("GET", "")).await;
    delayed_close(&hop, &mut gateway, "/", async {
        app.expect(&answered("ok")).await;
        pause();
        advance(Duration::from_millis(250)).await;
        tokio::task::yield_now().await;
        resume();
        true
    })
    .await;
    let events = [lab.event().await, lab.event().await];
    assert_eq!(kinds(&events), ["tunnel.opened", "tunnel.closed"], "{events:?}");
    assert_eq!(sample(&lab)["activeCount"], 0);
    app.leave().await;
}

/// 后序响应已经收全但还没有写给应用。应用离开时不能等失联的出口完成 TLS 关闭。
#[tokio::test]
async fn leaving_with_an_undelivered_response_cancels_pending_tls_shutdown() {
    let mut gateway = Gateway::start(LONG).await;
    let hop = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut lab = patient(hop.local_addr().unwrap());
    let mut app = App::open(&lab).await;
    app.send(request("GET", "")).await;
    let (mut client, _) = soon(hop.accept()).await.unwrap();
    let mut exit = TcpStream::connect(gateway.address).await.unwrap();
    let forwarding = tokio::spawn(async move { copy_bidirectional(&mut client, &mut exit).await });
    let (first, _) = granted(&mut gateway, "/").await;
    app.send(request("GET", "").replace("h.test", &host("/queued"))).await;
    delayed_close(&hop, &mut gateway, "/queued", async {
        soon(async {
            while sample(&lab)["tunnels"][1]["phase"] != "draining" {
                tokio::task::yield_now().await;
            }
        })
        .await;
        app.quiet().await;
        timeout(Duration::from_secs(2), app.leave()).await.expect("未交付的响应仍在等待 TLS 关闭");
        assert_eq!(sample(&lab)["activeCount"], 0);
        false
    })
    .await;
    first.cancelled().await;
    let _ = soon(forwarding).await.unwrap();
    let events = [lab.event().await, lab.event().await, lab.event().await, lab.event().await];
    assert_eq!(kinds(&events), ["tunnel.opened", "tunnel.opened", "tunnel.interrupted", "tunnel.interrupted"]);
    assert!(events[2..].iter().all(|event| event["code"] == "ABORT_ERR"));
}

/// 响应定界独立于隧道收尾。出口没有发 END 就中断时，应用仍得到完整响应，下一条请求照常处理。
#[tokio::test]
async fn a_failed_close_after_a_complete_response_is_a_tunnel_interruption() {
    let mut gateway = Gateway::start(LONG).await;
    let mut lab = patient(gateway.address);
    let mut app = App::open(&lab).await;
    app.send(request("GET", "")).await;
    let (session, _) = granted(&mut gateway, "/").await;
    session.send(answer("ok"));
    assert_eq!(soon(session.tunnel.read()).await, Ok(None));
    drop(session);
    app.expect(&answered("ok")).await;
    let events = [lab.event().await, lab.event().await];
    assert_eq!(kinds(&events), ["tunnel.opened", "tunnel.interrupted"]);
    assert_eq!(events[0]["tunnelID"], events[1]["tunnelID"]);
    assert_eq!((&events[1]["level"], &events[1]["message"]), (&"ERROR".into(), &"隧道中断".into()));
    assert_eq!(sample(&lab)["activeCount"], 0);
    app.send(request("GET", "")).await;
    granted(&mut gateway, "/").await.0.reply(answer("next")).await;
    app.expect(&answered("next")).await;
    app.leave().await;
    assert_eq!(gateway.connections(), 2);
}

#[tokio::test]
async fn a_reset_after_a_complete_direct_response_keeps_its_cause() {
    let mut lab = direct();
    let origin = Origin::start().await;
    let mut app = App::open(&lab).await;
    app.send(origin.get("/")).await;
    let (mut site, _) = origin.request().await;
    site.send(answer("ok")).await;
    site.ends(Ended::Fin).await;
    site.reset();
    app.expect(&answered("ok")).await;
    let events = [lab.event().await, lab.event().await];
    assert_eq!(kinds(&events), ["tunnel.opened", "tunnel.interrupted"]);
    assert_eq!(events[1]["code"], "ECONNRESET");
    app.leave().await;
}

/// 源站不给 FIN，宽限结束后已释放直连，但应用还没发完请求体。
#[tokio::test]
async fn a_released_direct_connection_drains_until_the_upload_finishes() {
    let mut lab = direct();
    let origin = Origin::start().await;
    let mut app = App::open(&lab).await;
    app.send(format!("POST {} HTTP/1.1\r\nHost: h\r\nContent-Length: 2\r\n\r\nA", origin.url("/"))).await;
    let (mut site, head) = origin.request().await;
    site.expect("A").await;
    let response = "HTTP/1.1 413 Too Large\r\nDate: now\r\nContent-Length: 0\r\n\r\n";
    site.send(response).await;
    site.ends(Ended::Fin).await;
    app.expect("HTTP/1.1 413 Too Large\r\nDate: now\r\nContent-Length: 0\r\nConnection: keep-alive\r\n\r\n").await;
    pause();
    tokio::time::sleep(Duration::from_millis(250)).await;
    resume();
    let held = sample(&lab);
    assert_eq!(held["activeCount"], 1);
    assert_eq!(held["tunnels"][0]["phase"], "draining");
    app.send("B").await;
    assert_eq!(kinds(&lab.events_until("tunnel.closed").await), ["tunnel.opened", "tunnel.closed"]);
    let total = sample(&lab);
    assert_eq!(total["activeCount"], 0);
    assert_eq!(total["directUpBytes"], head.len() + 1);
    assert_eq!(total["directDownBytes"], response.len());
    app.leave().await;
}

/// 直连已经因无效响应复位，仍在排队的 502 不表示上游还能转发。
#[tokio::test]
async fn a_released_direct_connection_drains_while_the_gateway_error_is_queued() {
    let lab = direct();
    let origin = Origin::start().await;
    let mut app = App::open(&lab).await;
    app.send(origin.get("/first")).await;
    let (mut first, _) = origin.request().await;
    app.send(origin.get("/second")).await;
    let (mut second, _) = origin.request().await;
    second.send("NOT HTTP\r\n\r\n").await;
    second.ends(Ended::Reset).await;
    let held = sample(&lab);
    assert_eq!(held["activeCount"], 2);
    assert_eq!(held["tunnels"][0]["phase"], "forwarding");
    assert_eq!(held["tunnels"][1]["phase"], "draining");
    first.send(answer("ok")).await;
    first.finish().await;
    app.expect(&answered("ok")).await;
    app.expect(&refusal("502 Bad Gateway")).await;
    app.ends(Ended::Fin).await;
    app.released().await;
    assert_eq!(sample(&lab)["activeCount"], 0);
}

/// 每种结束方式只留下一个结果，最初的原因不会被随后的关闭覆盖。
#[tokio::test]
async fn each_ending_keeps_its_first_reason() {
    #[derive(Clone, Copy, Debug)]
    enum Mode {
        CancelledWhileWaiting,
        CancelledWhileUploading,
        AnsweredEarly,
        Silent,
        StalledAfterHead,
        Truncated,
    }
    let mut gateway = Gateway::start(LONG).await;
    for (mode, code, message) in [
        (Mode::CancelledWhileWaiting, Some("ABORT_ERR"), "应用已取消请求"),
        (Mode::CancelledWhileUploading, Some("ABORT_ERR"), "应用已取消请求"),
        (Mode::AnsweredEarly, None, "隧道已关闭"),
        (Mode::Silent, Some("ETIMEDOUT"), "请求无进展"),
        (Mode::StalledAfterHead, Some("ETIMEDOUT"), "请求无进展"),
        (Mode::Truncated, Some("ERR_INCOMPLETE_RESPONSE"), "响应中断"),
    ] {
        let stall = Duration::from_millis(700);
        let mut lab = TestEntry::with(gateway.address, TOKEN, None, LONG, stall);
        let mut app = App::open(&lab).await;
        let uploading = matches!(mode, Mode::CancelledWhileUploading | Mode::AnsweredEarly);
        app.send(request("POST", if uploading { "Content-Length: 2\r\n" } else { "Content-Length: 1\r\n" }) + "A")
            .await;
        let (mut session, _) = granted(&mut gateway, "/").await;
        assert_eq!(session.take(1).await, b"A");
        let early = "HTTP/1.1 413 Too Large\r\nContent-Length: 0\r\n\r\n";
        let partial = "HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\nA";
        let mut received = 0;
        match mode {
            Mode::CancelledWhileWaiting | Mode::CancelledWhileUploading => app.leave().await,
            Mode::AnsweredEarly => {
                session.send(early);
                app.until("\r\n\r\n").await;
                app.quiet().await;
                assert_eq!(sample(&lab)["activeCount"], 1, "剩余的上传还没有读完");
                app.send("B").await;
                app.finish().await;
                app.ends(Ended::Fin).await;
                app.released().await;
                received = early.len();
            }
            Mode::Silent => {
                app.expect(&refusal("504 Gateway Timeout")).await;
                app.released().await;
            }
            Mode::StalledAfterHead | Mode::Truncated => {
                session.send(partial);
                app.until("\r\n\r\nA").await;
                if let Mode::Truncated = mode {
                    session.tunnel.finish();
                }
                app.ends(Ended::Reset).await;
                app.released().await;
                received = partial.len();
            }
        }
        let events = [lab.event().await, lab.event().await];
        let kind = if code.is_some() { "tunnel.interrupted" } else { "tunnel.closed" };
        assert_eq!(kinds(&events), ["tunnel.opened", kind], "{mode:?}");
        assert_eq!((events[1]["code"].as_str(), &events[1]["message"]), (code, &message.into()), "{mode:?}");
        assert_eq!(events[0]["tunnelID"], events[1]["tunnelID"]);
        no_more_events(&mut lab).await;
        // 入口自己的应答不算下载流量。
        let total = sample(&lab);
        assert_eq!((&total["activeCount"], &total["downBytes"]), (&0.into(), &received.into()), "{mode:?}");
    }
}

/// 排队的内容填满缓冲后，复位要立即释放，正常结束则一个字节也不能丢。
#[tokio::test]
async fn early_data_behind_a_waiting_request_survives_unless_the_application_leaves() {
    let mut gateway = Gateway::start(LONG).await;
    let payload = pattern(2 << 20);
    for connect in [true, false] {
        for leaves in [true, false] {
            let mut lab = patient(gateway.address);
            let mut app = App::open(&lab).await;
            app.send(request("GET", "")).await;
            let (first, _) = granted(&mut gateway, "/").await;
            let connections = gateway.connections();
            app.send(if connect {
                "CONNECT h.test:443 HTTP/1.1\r\n\r\n".to_owned()
            } else {
                request("PUT", &format!("Content-Length: {}\r\n", payload.len()))
            })
            .await;
            app.quiet().await;
            let sent = app.fill_up(&payload).await;
            assert_eq!(sample(&lab)["activeCount"], 1);
            if leaves {
                // 应用写满了窗口时，macOS 偶尔会丢弃它的复位，要到保活探测（30 秒）才能得知。
                let limit = Duration::from_secs(if cfg!(target_os = "macos") { 40 } else { 10 });
                tokio::time::timeout(limit, app.depart()).await.expect("入口没有释放连接").unwrap();
                first.cancelled().await;
                let events = lab.events_until("tunnel.interrupted").await;
                assert_eq!((events.len(), &events[1]["code"]), (2, &"ABORT_ERR".into()));
                no_more_events(&mut lab).await;
                assert_eq!(gateway.connections(), connections);
                continue;
            }
            let receiving = async {
                first.reply(answer("first")).await;
                let mut second = gateway.next().await;
                second.grant();
                if !connect {
                    second.until("\r\n\r\n").await;
                }
                assert!(second.take(payload.len()).await == payload);
                if connect {
                    assert_eq!(soon(second.tunnel.read()).await, Ok(None));
                }
                second.reply(if connect { "ok".to_owned() } else { answer("ok") }).await;
            };
            let sending = async {
                app.send(&payload[sent..]).await;
                app.finish().await;
                app.expect(&answered("first")).await;
                let (rest, ended) = app.rest().await;
                assert!(rest.ends_with(b"ok") && ended == Ended::Fin);
            };
            tokio::join!(receiving, sending);
            app.released().await;
            let mut events = lab.events_until("tunnel.closed").await;
            events.extend(lab.events_until("tunnel.closed").await);
            assert_eq!(events.len(), 4);
            assert_eq!(sample(&lab)["activeCount"], 0);
        }
    }
}

/// 前一条响应占满了写给应用的缓冲，后一条仍在建链时应用离开。
#[tokio::test]
async fn leaving_behind_a_blocked_response_cancels_the_next_opening() {
    let mut gateway = Gateway::start(LONG).await;
    let mut lab = patient(gateway.address);
    let mut app = App::open(&lab).await;
    app.send(request("GET", "")).await;
    let (first, _) = granted(&mut gateway, "/").await;
    let large = pattern(16 << 20);
    first.send(format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", large.len()));
    first.send(&large);
    app.send(request("GET", "Content-Length: 100000\r\n")).await;
    let second = gateway.next().await;
    app.send(pattern(100_000)).await;
    // 等到写给应用的一侧不再前进。
    let mut before = Value::Null;
    loop {
        tokio::time::sleep(PAUSE).await;
        let now = sample(&lab)["downBytes"].take();
        if now == before {
            break;
        }
        before = now;
    }
    app.leave().await;
    second.cancelled().await;
    soon(first.tunnel.failed()).await;
    let mut events = vec![lab.event().await, lab.event().await, lab.event().await];
    events.sort_by_key(|event| event["kind"].as_str().unwrap().to_owned());
    assert_eq!(kinds(&events), ["tunnel.failed", "tunnel.interrupted", "tunnel.opened"]);
    assert_eq!((&events[0]["code"], &events[0]["stage"]), (&"ABORT_ERR".into(), &"OPEN/RESULT".into()));
    no_more_events(&mut lab).await;
    assert_eq!(sample(&lab)["activeCount"], 0);
}

/// 握手、状态字节和心跳都不是应用流量，早到的数据则要计入。
#[tokio::test]
async fn connect_counts_only_application_bytes() {
    let mut gateway = Gateway::start(Duration::from_millis(900)).await;
    let mut lab = patient(gateway.address);
    let mut app = App::open(&lab).await;
    app.send("CONNECT h.test:443 HTTP/1.1\r\n\r\nupload").await;
    let mut session = gateway.next().await;
    assert_eq!(sample(&lab)["activeCount"], 0);
    session.send("\0early");
    session.tunnel.monitor();
    app.expect("HTTP/1.1 200 Connection Established\r\n\r\nearly").await;
    assert_eq!(session.take(6).await, b"upload");
    let opened = lab.event().await;
    tokio::time::sleep(Duration::from_millis(400)).await;
    let live = sample(&lab);
    let row = &live["tunnels"][0];
    assert_eq!((&row["protocol"], &row["tunnelID"]), (&"CONNECT".into(), &opened["tunnelID"]));
    assert_eq!((&row["upBytes"], &row["downBytes"], &row["phase"]), (&6.into(), &5.into(), &"forwarding".into()));
    let (own, entry) = (app.stream.local_addr().unwrap(), app.stream.peer_addr().unwrap());
    let addresses = ["peerHost", "peerPort", "localHost", "localPort"].map(|name| &row[name]);
    assert_eq!(addresses, [&json!(own.ip()), &json!(own.port()), &json!(entry.ip()), &json!(entry.port())]);
    assert_eq!(row.get("realIP"), None, "出口的地址不是目标的地址");
    app.finish().await;
    assert_eq!(soon(session.tunnel.read()).await, Ok(None));
    assert_eq!(sample(&lab)["tunnels"][0]["phase"], "halfClosed");
    session.reply("!").await;
    let (rest, ended) = app.rest().await;
    assert_eq!((&rest[..], ended), (&b"!"[..], Ended::Fin));
    app.released().await;
    let closed = lab.event().await;
    assert_eq!((&closed["kind"], &closed["tunnelID"]), (&"tunnel.closed".into(), &row["tunnelID"]));
    let total = sample(&lab);
    assert_eq!((&total["upBytes"], &total["downBytes"]), (&6.into(), &6.into()));
    let mut receipt = row.clone();
    (receipt["phase"], receipt["downBytes"]) = ("closed".into(), 6.into());
    receipt["elapsedMs"] = closed["elapsedMs"].clone();
    assert_eq!(total["recentClosed"], json!([receipt]));
}

/// CONNECT 隧道中断时应用看到复位，事件带着原因。
#[tokio::test]
async fn a_broken_connect_tunnel_resets_the_application() {
    let mut gateway = Gateway::start(LONG).await;
    let mut lab = patient(gateway.address);
    let mut app = App::open(&lab).await;
    app.send("CONNECT h.test:443 HTTP/1.1\r\n\r\n").await;
    let session = gateway.next().await;
    session.grant();
    session.send("partial");
    app.expect("HTTP/1.1 200 Connection Established\r\n\r\npartial").await;
    drop(session);
    app.ends(Ended::Reset).await;
    app.released().await;
    let events = [lab.event().await, lab.event().await];
    assert_eq!(kinds(&events), ["tunnel.opened", "tunnel.interrupted"]);
    assert_eq!((&events[1]["level"], &events[1]["message"]), (&"ERROR".into(), &"隧道中断".into()));
}
