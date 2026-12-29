//! 认证、分帧、存活检测与关闭。

mod support;

use bytes::Bytes;
use socket2::SockRef;
use std::{net::Shutdown, os::fd::AsFd, time::Duration};
use support::*;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt};
use wataru_base::{Fault, clock::Tick, sock};
use wataru_tunnel::{
    Channel, Protocol, Tunnel,
    frame::{CANCEL_FRAME, END_FRAME, HEARTBEAT_FRAME, data_header},
    handshake::{admit, login},
    link::{Framing, Lifetime},
    meter::Phase,
    proto::{Exact, Patient},
};

fn data(payload: &[u8]) -> Vec<u8> {
    [&data_header(payload.len())[..], payload].concat()
}

#[tokio::test]
async fn credentials_and_lifetimes_have_a_fixed_wire_form() {
    for protocol in [Protocol::Tcp, Protocol::Packet] {
        let (client, mut server) = channel(protocol).await;
        let key = token(9);
        let opening = login(client, &key, Duration::from_millis(90_000));
        let exit = async {
            let mut hello = [0; 37];
            server.read_exact(&mut hello).await.unwrap();
            assert_eq!(hello[0], 1);
            assert_eq!(hello[1..33], [9; 32]);
            assert_eq!(hello[33..], [0, 1, 0x5f, 0x90]);
            // 应答与早到的应用数据同批到达，后者不能丢失。
            server.write_all(&[&[0, 0, 0, 0x75, 0x30][..], &data(b"early")].concat()).await.unwrap();
            server.flush().await.unwrap();
        };
        let (tunnel, ()) = soon(async { tokio::join!(opening, exit) }).await;
        assert_eq!(soon(tunnel.unwrap().read()).await.unwrap().unwrap(), "early");
    }
}

#[tokio::test]
async fn a_wrong_credential_is_refused_on_both_sides() {
    let (client, server) = channel(Protocol::Tcp).await;
    let (wrong, right) = (token(1), token(2));
    let (client, server) =
        soon(async { tokio::join!(login(client, &wrong, SECOND), admit(server, &right, SECOND, SECOND)) }).await;
    assert_eq!(client.err().unwrap().code(), "ERR_TUNNEL_AUTH");
    assert_eq!(server.err().unwrap().code(), "ERR_TUNNEL_AUTH");
}

#[tokio::test]
async fn malformed_credentials_end_the_connection_without_a_reply() {
    let key = [2; 32];
    let unknown = [0, 2, 6, 7, 0xff].map(|version| (version, [0, 0, 1, 0], "不支持的隧道认证版本"));
    let endless = [[0; 4], [0x80, 0, 0, 0]].map(|lifetime| (1, lifetime, "对端隧道存活超时超出定时器范围"));
    for (version, lifetime, message) in unknown.into_iter().chain(endless) {
        let hello = [&[version][..], &key, &lifetime].concat();
        let (mut client, server) = channel(Protocol::Tcp).await;
        client.write_all(&hello).await.unwrap();
        client.flush().await.unwrap();
        let fault = soon(admit(server, &token(2), SECOND, SECOND)).await.err().unwrap();
        assert_eq!(fault.to_string(), message);
        assert!(soon(read_all(&mut client)).await.0.is_empty());
    }
}

#[tokio::test]
async fn a_silent_client_cannot_hold_the_handshake() {
    let (mut client, server) = channel(Protocol::Tcp).await;
    client.write_all(&[1, 1, 2]).await.unwrap();
    client.flush().await.unwrap();
    let fault = soon(admit(server, &token(2), SECOND, Duration::from_millis(40))).await.err().unwrap();
    assert_eq!((fault.code(), fault.to_string()), ("ETIMEDOUT", "握手阶段空闲超时（40ms）".into()));
}

/// 外层映射可能吞掉 FIN，取消中的认证要在 TLS 内告诉出口。
#[tokio::test]
async fn cancelling_authentication_ends_tls_politely() {
    for protocol in [Protocol::Tcp, Protocol::Packet] {
        let (client, mut server) = channel(protocol).await;
        let key = token(3);
        let opening = tokio::spawn(async move { login(client, &key, SECOND).await.err() });
        server.read_exact(&mut [0; 37]).await.unwrap();
        opening.abort();
        assert_eq!(soon(read_all(&mut server)).await, (Vec::new(), true));
    }
}

#[tokio::test]
async fn both_directions_carry_bulk_data_and_end_independently() {
    let (client, server) = tunnels(Protocol::Tcp, SECOND, SECOND).await;
    client.monitor();
    server.monitor();
    let (up, down) = (pattern(9_000_001, 1), pattern(7_654_321, 2));
    let send = async |tunnel: &Tunnel, bytes: &[u8], step: usize| {
        for part in bytes.chunks(step) {
            tunnel.write(Bytes::copy_from_slice(part)).await.unwrap();
        }
        tunnel.finish();
    };
    let ((), (), received, answered) = soon(async {
        tokio::join!(send(&client, &up, 40_000), send(&server, &down, 1_000), collect(&server), collect(&client))
    })
    .await;
    assert!(received.unwrap() == up && answered.unwrap() == down);
    let (first, second) = soon(async { tokio::join!(client.closed(), server.closed()) }).await;
    assert_eq!((first, second), (Ok(()), Ok(())));
}

#[tokio::test]
async fn an_ended_direction_leaves_the_other_open() {
    let (client, server) = tunnels(Protocol::Tcp, SECOND, SECOND).await;
    client.write(&b"request"[..]).await.unwrap();
    client.finish();
    assert_eq!(soon(collect(&server)).await.unwrap(), b"request");
    assert_eq!(server.meter().phase(), Phase::HalfClosed);
    tokio::time::sleep(Duration::from_millis(20)).await;
    server.write(&b"late answer"[..]).await.unwrap();
    server.finish();
    assert_eq!(soon(collect(&client)).await.unwrap(), b"late answer");
    assert_eq!(soon(client.closed()).await, Ok(()));
    assert_eq!(client.meter().phase(), Phase::Draining);
}

/// 请求发完之后，应答可能很久才来。双方照常发送心跳，等待不能被当成对端失联。
#[tokio::test]
async fn waiting_after_an_end_may_exceed_the_lifetime() {
    let lifetime = Duration::from_millis(1_500);
    let wait = async |client_first| {
        let (client, server) = tunnels(Protocol::Tcp, lifetime, lifetime).await;
        client.monitor();
        server.monitor();
        let (first, second) = if client_first { (&client, &server) } else { (&server, &client) };
        first.finish();
        assert_eq!(soon(collect(second)).await.unwrap(), b"");
        tokio::time::sleep(lifetime * 2).await;
        second.write(&b"late answer"[..]).await.unwrap();
        second.finish();
        assert_eq!(soon(collect(first)).await.unwrap(), b"late answer");
        assert_eq!(soon(client.closed()).await, Ok(()));
        assert_eq!(soon(server.closed()).await, Ok(()));
    };
    tokio::join!(wait(true), wait(false));
}

#[tokio::test]
async fn exact_reads_leave_the_rest_in_order() {
    let (client, server) = tunnels(Protocol::Tcp, SECOND, SECOND).await;
    let body = pattern(400_000, 3);
    let (sent, checked) = soon(async {
        tokio::join!(
            async {
                for part in body.chunks(7_000) {
                    client.write(Bytes::copy_from_slice(part)).await.unwrap();
                }
                client.finish();
            },
            async {
                let head = server.read_exact(3).await.unwrap();
                let middle = server.read_exact(300_000).await.unwrap();
                [&head[..], &middle, &collect(&server).await.unwrap()].concat()
            }
        )
    })
    .await;
    assert_eq!(sent, ());
    assert!(checked == body);
    assert!(soon(server.read_exact(1)).await.is_err());
}

/// 协商不能依赖未收齐的 DATA 帧，即使 RESULT 本身只占第一字节。
#[tokio::test]
async fn negotiation_only_consumes_complete_data_frames() {
    let (tls, mut peer) = channel(Protocol::Tcp).await;
    let early = [&data_header(2)[..], &[0]].concat();
    let lifetime = Lifetime { own: SECOND, peer: SECOND };
    let tunnel = Tunnel::start(tls, &early, Framing::Frames, lifetime).unwrap();
    let mut result = std::pin::pin!(tunnel.read_exact(1));
    tokio::select! {
        biased;
        value = &mut result => panic!("残帧提前交接: {value:?}"),
        () = std::future::ready(()) => {}
    }
    // 完成第一帧，同时开始另一个最终未发完的帧。已完成的内容不受影响。
    peer.write_all(&[1, 0, 0, 2, 7]).await.unwrap();
    peer.shutdown().await.unwrap();
    assert_eq!(soon(result).await.unwrap()[0], 0);
    assert_eq!(soon(tunnel.read_exact(1)).await.unwrap()[0], 1);
    assert!(soon(tunnel.read_exact(1)).await.is_err());
}

/// 一帧尚未收全时不能交接，但有效的分段仍是进展。
#[tokio::test]
async fn fragments_refresh_the_open_idle_limit_without_splitting_a_frame() {
    let (tunnel, mut peer) = against_raw(Protocol::Tcp, PATIENCE).await;
    let input = Patient { source: &tunnel, idle: SECOND };
    let writing = async {
        peer.write_all(&data_header(5)).await.unwrap();
        for byte in 1..=5 {
            peer.write_all(&[byte]).await.unwrap();
            peer.flush().await.unwrap();
            if byte != 5 {
                tokio::time::sleep(SECOND / 3).await;
            }
        }
    };
    let (read, ()) = tokio::join!(input.read_some(5), writing);
    assert_eq!(&read.unwrap()[..], &[1, 2, 3, 4, 5]);
}

/// 只有完整的双向 END 才是正常结束，其余都不能让应用以为数据完整。
#[tokio::test]
async fn truncation_is_never_a_clean_end() {
    let truncated = "隧道被截断：双向应用 END 完成前 TLS 已结束";
    let after_end = "应用 END 之后仍有数据";
    // 已经收到的前缀照常交付，随后必须报告失败。
    for (bytes, prefix, message) in [
        (vec![], "", truncated),
        (data(b"partial"), "partial", truncated),
        (data(b"partial")[..6].to_vec(), "par", truncated),
        ([&END_FRAME[..], &data(b"x")].concat(), "", after_end),
        ([&END_FRAME[..], &[0]].concat(), "", after_end),
        ([&END_FRAME[..], &END_FRAME].concat(), "", after_end),
        (CANCEL_FRAME.to_vec(), "", "未知帧类型 0x3"),
    ] {
        let (tunnel, mut peer) = against_raw(Protocol::Tcp, SECOND).await;
        peer.write_all(&bytes).await.unwrap();
        peer.shutdown().await.unwrap();
        assert_eq!(soon(tunnel.failed()).await.to_string(), message, "{bytes:?}");
        if !prefix.is_empty() {
            assert_eq!(tunnel.read().await.unwrap().unwrap(), prefix);
        }
        assert!(tunnel.read().await.is_err() && tunnel.write(&b"x"[..]).await.is_err());
        assert!(soon(tunnel.closed()).await.is_err());
    }
}

/// 应用已请求结束，但前面的 DATA 还没发完，不能把对端的取消认作正常关闭。
#[tokio::test]
async fn a_queued_finish_is_not_a_sent_end() {
    let (mut local, mut peer) = channel(Protocol::Tcp).await;
    peer.write_all(&END_FRAME).await.unwrap();
    peer.shutdown().await.unwrap();
    // 接管时对端的 END 和 TLS EOF 都已经到达；第一批发送装不下全部 DATA。
    let mut early = [0; 3];
    local.read_exact(&mut early).await.unwrap();
    assert_eq!(local.read(&mut [0]).await.unwrap(), 0);
    let lifetime = Lifetime { own: SECOND, peer: SECOND };
    let tunnel = Tunnel::start(local, &early, Framing::Frames, lifetime).unwrap();
    tunnel.write(vec![1; 128 * 1024]).await.unwrap();
    tunnel.finish();
    let (closed, _) = soon(async { tokio::join!(tunnel.closed(), read_all(&mut peer)) }).await;
    assert_eq!(closed.unwrap_err().to_string(), "隧道被截断：双向应用 END 完成前 TLS 已结束");
}

/// 数据和 END 一起排队，但 TLS 无法把全部数据刷进小窗口。
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_buffered_end_is_not_a_flushed_end() {
    let (local, mut peer) = narrow(Protocol::Tcp).await;
    let lifetime = Lifetime { own: PATIENCE, peer: PATIENCE };
    let tunnel = Tunnel::start(local, &[], Framing::Frames, lifetime).unwrap();
    tunnel.write(vec![1; 60_000]).await.unwrap();
    tunnel.finish();
    // 首帧已发出，余下的 DATA 和 END 仍在排空。对端此时提前结束。
    let mut first = [0; 3];
    soon(peer.read_exact(&mut first)).await.unwrap();
    assert_eq!(first, data_header(16_381));
    peer.write_all(&END_FRAME).await.unwrap();
    peer.shutdown().await.unwrap();
    soon(tunnel.ended()).await;
    let (closed, _) = soon(async { tokio::join!(tunnel.closed(), read_all(&mut peer)) }).await;
    assert_eq!(closed.unwrap_err().to_string(), "隧道被截断：双向应用 END 完成前 TLS 已结束");
}

/// 双向都请求结束不等于双方已经发出 END。只要仍有心跳，慢读的时间不应挤占 TLS 关闭预算。
#[cfg(target_os = "linux")]
#[tokio::test]
async fn sending_the_tcp_tail_does_not_consume_the_tls_close_deadline() {
    let (local, mut peer) = narrow(Protocol::Tcp).await;
    let lifetime = Lifetime { own: SECOND, peer: SECOND };
    let tunnel = Tunnel::start(local, &[], Framing::Frames, lifetime).unwrap();
    tunnel.monitor();
    tunnel.write(vec![1; 60_000]).await.unwrap();
    tunnel.finish();
    peer.write_all(&END_FRAME).await.unwrap();
    peer.flush().await.unwrap();
    soon(tunnel.ended()).await;
    let started = Tick::now();
    while started.elapsed() < SECOND * 2 {
        peer.write_all(&HEARTBEAT_FRAME).await.unwrap();
        peer.flush().await.unwrap();
        tokio::time::sleep(SECOND / 8).await;
        assert!(tunnel.failure().is_none(), "{:?}", tunnel.failure());
    }
    let (tail, clean) = soon(read_all(&mut peer)).await;
    assert!(clean);
    let mut decoder = wataru_tunnel::frame::Decoder::new(false);
    let mut bytes = vec![];
    decoder.feed(&tail, |part| bytes.extend_from_slice(part)).unwrap();
    assert!(decoder.ended() && decoder.is_complete());
    assert_eq!(bytes.len(), 60_000);
    peer.shutdown().await.unwrap();
    soon(tunnel.closed()).await.unwrap();
}

/// 出口拒绝目标时写完状态和 END 就关闭 TLS，不等我方的 END。
#[tokio::test]
async fn complete_input_stays_readable_after_the_peer_cuts_the_local_side() {
    let (tunnel, mut peer) = against_raw(Protocol::Tcp, SECOND).await;
    peer.write_all(&[&data(b"refused")[..], &END_FRAME].concat()).await.unwrap();
    peer.shutdown().await.unwrap();
    assert_eq!(soon(tunnel.failed()).await.to_string(), "隧道被截断：双向应用 END 完成前 TLS 已结束");
    assert_eq!(soon(collect(&tunnel)).await.unwrap(), b"refused");
    assert!(tunnel.push("late").is_err());
    assert!(soon(tunnel.closed()).await.is_err());
}

#[tokio::test]
async fn a_batch_with_bytes_after_end_never_looks_finished() {
    let (tunnel, mut peer) = against_raw(Protocol::Tcp, SECOND).await;
    peer.write_all(&[&data(b"body")[..], &END_FRAME, &[9]].concat()).await.unwrap();
    peer.flush().await.unwrap();
    soon(tunnel.failed()).await;
    assert!(!tunnel.received_end());
    assert_eq!(tunnel.read().await.unwrap().unwrap(), "body");
    assert!(tunnel.read().await.is_err());
}

/// 驱动第一次轮询前已有反向写入排队、已解密但未消费的完整 DATA 和 TCP 复位。
#[tokio::test]
async fn a_reset_does_not_discard_decrypted_data() {
    let (mut local, mut peer) = channel(Protocol::Tcp).await;
    let reply = data(b"reply");
    peer.write_all(&reply).await.unwrap();
    peer.flush().await.unwrap();
    assert_eq!(soon(local.fill_buf()).await.unwrap(), reply);
    let witness = local.get_ref().0.tcp().as_fd().try_clone_to_owned().unwrap();
    let lifetime = Lifetime { own: SECOND, peer: SECOND };
    let tunnel = Tunnel::start(local, &[], Framing::Frames, lifetime).unwrap();
    tunnel.push("request").unwrap();
    SockRef::from(peer.get_ref().0.tcp()).set_linger(Some(Duration::ZERO)).unwrap();
    drop(peer);
    // 独立的 I/O 驱动确认复位已到，不取走错误，也不给本线程的隧道驱动提前调度的机会。
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        runtime.block_on(async {
            let witness = tokio::net::TcpStream::from_std(witness.into()).unwrap();
            soon(sock::broken(&witness)).await;
        });
    })
    .join()
    .unwrap();

    assert_eq!(soon(tunnel.read()).await.unwrap().unwrap(), "reply");
    let fault = soon(tunnel.read()).await.unwrap_err();
    assert!(matches!(fault.code(), "ECONNRESET" | "EPIPE"), "{fault:?}");
    assert_eq!(soon(tunnel.closed()).await.unwrap_err(), fault);
}

/// 应答跨两条 TLS 记录。仅关闭本地写侧，使下一次写入必定失败，对端保持连接且不再发送。
#[tokio::test]
async fn a_write_failure_preserves_ready_tls_records() {
    let illegal = [&END_FRAME[..], &data(b"after end")].concat();
    let partial = [&data_header(2)[..], b"p"].concat();
    for (tail, fragment) in [(vec![], false), (illegal, false), (partial, true)] {
        let (mut local, mut peer) = channel(Protocol::Tcp).await;
        let first = [&data_header(8)[..], b"\0wel"].concat();
        peer.write_all(&first).await.unwrap();
        peer.flush().await.unwrap();
        assert_eq!(soon(local.fill_buf()).await.unwrap(), first);
        peer.write_all(&[&b"come"[..], &tail].concat()).await.unwrap();
        peer.flush().await.unwrap();
        let tcp = local.get_ref().0.tcp();
        assert_eq!(soon(tcp.peek(&mut [0])).await.unwrap(), 1);
        SockRef::from(tcp).shutdown(Shutdown::Write).unwrap();

        let lifetime = Lifetime { own: SECOND, peer: SECOND };
        let tunnel = Tunnel::start(local, &[], Framing::Frames, lifetime).unwrap();
        tunnel.push("request").unwrap();
        assert_eq!(soon(tunnel.read_exact(1)).await.unwrap()[0], 0);
        let fault = tunnel.failure().expect("交接成功状态前必须公布已发生的写入失败");
        assert_eq!(fault.code(), "EPIPE");
        assert_eq!(tunnel.read_exact(7).await.unwrap(), "welcome");
        assert_eq!(tunnel.read_exact(1).await.unwrap_err(), fault);
        if fragment {
            assert_eq!(tunnel.read().await.unwrap().unwrap(), "p");
        }
        assert_eq!(tunnel.read().await.unwrap_err(), fault);
        assert!(!tunnel.received_end());
        assert_eq!(soon(tunnel.closed()).await.unwrap_err(), fault);
    }
}

/// 取消之前已经排队的数据照常送出，再以各协议的方式表明中断，不补发 END。
#[tokio::test]
async fn queued_data_is_sent_before_a_cancellation() {
    let body = pattern(60_000, 6);
    for (protocol, notice, clean) in
        [(Protocol::Tcp, &[][..], true), (Protocol::Packet, &CANCEL_FRAME, false), (Protocol::Bridge, &[], false)]
    {
        let (tunnel, mut peer) = against_raw(protocol, SECOND).await;
        // 驱动任务还没有机会运行，数据全部停在队列里。
        tunnel.push(Bytes::from(body.clone())).unwrap();
        tunnel.destroy(Fault::plain("应用已复位"));
        assert!(tunnel.read().await.is_err());
        let (received, ended) = soon(read_all(&mut peer)).await;
        let frames: Vec<u8> = body.chunks(16 * 1024 - 3).flat_map(data).collect();
        assert!(received == [&frames[..], notice].concat(), "{protocol:?}: 收到 {} 字节", received.len());
        assert_eq!(ended, clean, "{protocol:?}");
    }
}

#[tokio::test]
async fn tls_must_close_in_time_after_both_ends() {
    let own = Duration::from_millis(60);
    let (tunnel, mut peer) = against_raw(Protocol::Tcp, own).await;
    peer.write_all(&[&data(b"done")[..], &END_FRAME].concat()).await.unwrap();
    peer.flush().await.unwrap();
    tunnel.finish();
    assert_eq!(soon(collect(&tunnel)).await.unwrap(), b"done");
    let fault = soon(tunnel.closed()).await.unwrap_err();
    assert_eq!((fault.code(), fault.to_string()), ("ETIMEDOUT", "等待 TLS 关闭超时（60ms）".into()));
    // 对端先后收到 END 与 close_notify。
    assert_eq!(soon(read_all(&mut peer)).await, (END_FRAME.to_vec(), true));
}

#[tokio::test]
async fn heartbeats_flow_both_ways_and_silence_is_fatal() {
    // 每三分之一期限一次心跳。期限留得足够长，测试机繁忙时不会误判。
    let own = Duration::from_millis(900);
    let (tunnel, mut peer) = against_raw(Protocol::Tcp, own).await;
    let started = Tick::now();
    tunnel.monitor();
    let mut beat = [0; 3];
    for _ in 0..3 {
        soon(peer.read_exact(&mut beat)).await.unwrap();
        assert_eq!(beat, HEARTBEAT_FRAME);
        // 只要收到任意明文就重新计时，心跳本身不会交给应用。
        peer.write_all(&HEARTBEAT_FRAME).await.unwrap();
        peer.flush().await.unwrap();
    }
    assert!(started.elapsed() >= own - Duration::from_millis(10));
    let fault = soon(tunnel.failed()).await;
    assert_eq!((fault.code(), fault.to_string()), ("ETIMEDOUT", "隧道未收到对端数据（900ms）".into()));
    assert!(started.elapsed() >= own * 2 - Duration::from_millis(10));
}

#[tokio::test]
async fn the_shorter_lifetime_sets_the_heartbeat() {
    let (local, mut peer) = channel(Protocol::Tcp).await;
    let lifetime = Lifetime { own: Duration::from_secs(60), peer: Duration::from_millis(60) };
    let tunnel = Tunnel::start(local, &[], Framing::Frames, lifetime).unwrap();
    tunnel.monitor();
    let started = Tick::now();
    soon(peer.read_exact(&mut [0; 6])).await.unwrap();
    assert!(started.elapsed() < Duration::from_secs(2));
}

/// 本地停读时对端仍会被视为存活，恢复后重新计时；停读量有上限。
#[tokio::test]
async fn a_paused_reader_is_not_mistaken_for_a_dead_peer() {
    let own = Duration::from_millis(600);
    let (client, server) = tunnels(Protocol::Tcp, Duration::from_secs(30), own).await;
    client.monitor();
    server.monitor();
    let body = pattern(12_000_000, 4);
    let copy = body.clone();
    let sender = tokio::spawn(async move {
        for part in copy.chunks(64_000) {
            client.write(Bytes::copy_from_slice(part)).await.unwrap();
        }
        client.finish();
        client.closed().await
    });
    tokio::time::sleep(own * 2).await;
    assert!(!sender.is_finished(), "没有反压发送方");
    assert_eq!(server.failure(), None);
    assert!(soon(collect(&server)).await.unwrap() == body);
    server.finish();
    assert_eq!(soon(sender).await.unwrap(), Ok(()));
}

#[tokio::test]
async fn only_a_packet_end_cancels_the_pending_target() {
    for protocol in [Protocol::Tcp, Protocol::Packet] {
        for before in [true, false] {
            let (tunnel, mut peer) = against_raw(protocol, PATIENCE).await;
            let pending = before.then(|| tunnel.target_signal());
            peer.write_all(&END_FRAME).await.unwrap();
            peer.flush().await.unwrap();
            soon(tunnel.ended()).await;
            let pending = pending.unwrap_or_else(|| tunnel.target_signal());
            assert_eq!(pending.is_aborted(), protocol == Protocol::Packet);
            peer.shutdown().await.unwrap();
            assert!(soon(tunnel.closed()).await.is_err());
            assert!(pending.is_aborted());
        }
    }
}

#[tokio::test]
async fn cancelling_an_idle_tunnel_tells_the_peer_inside_tls() {
    // TCP 隧道用提前的 close_notify，数据报隧道用取消帧；都不补发 END。
    for (protocol, expected) in [(Protocol::Tcp, (vec![], true)), (Protocol::Packet, (CANCEL_FRAME.to_vec(), false))] {
        let (tunnel, mut peer) = against_raw(protocol, SECOND).await;
        tunnel.destroy(Fault::aborted("用户取消"));
        assert_eq!(tunnel.read().await.unwrap_err().to_string(), "用户取消");
        assert_eq!(soon(read_all(&mut peer)).await, expected);
        assert_eq!(soon(tunnel.closed()).await.unwrap_err().code(), "ABORT_ERR");
        let (tunnel, mut peer) = against_raw(protocol, SECOND).await;
        drop(tunnel);
        assert_eq!(soon(read_all(&mut peer)).await, expected);
    }
}

#[tokio::test]
async fn cancelling_before_the_driver_runs_does_not_send_a_requested_end() {
    for (protocol, notice, clean) in [(Protocol::Tcp, &[][..], true), (Protocol::Packet, &CANCEL_FRAME[..], false)] {
        for explicit in [true, false] {
            let (tunnel, mut peer) = against_raw(protocol, SECOND).await;
            tunnel.push("tail").unwrap();
            tunnel.finish();
            if explicit {
                tunnel.destroy(Fault::aborted("离开"));
            }
            drop(tunnel);
            assert_eq!(soon(read_all(&mut peer)).await, ([&data(b"tail")[..], notice].concat(), clean));
        }
    }
}

#[tokio::test]
async fn cancelling_after_the_local_end_is_not_a_clean_close() {
    // TCP 隧道的 close_notify 早于对端 END，仍是取消；数据报隧道已经结束写侧，直接关闭连接。
    for (protocol, clean) in [(Protocol::Tcp, true), (Protocol::Packet, false)] {
        let (tunnel, mut peer) = against_raw(protocol, SECOND).await;
        tunnel.finish();
        soon(peer.read_exact(&mut [0; 3])).await.unwrap();
        drop(tunnel);
        assert_eq!(soon(read_all(&mut peer)).await, (vec![], clean));
    }
}

#[tokio::test]
async fn the_peers_cancel_frame_is_reported_and_not_echoed() {
    let (tunnel, mut peer) = against_raw(Protocol::Packet, SECOND).await;
    peer.write_all(&CANCEL_FRAME).await.unwrap();
    peer.flush().await.unwrap();
    assert_eq!(soon(tunnel.failed()).await.code(), "ERR_PACKET_CANCELLED");
    assert_eq!(soon(read_all(&mut peer)).await, (vec![], false));
}

/// 写满后取消不能强行排空，也不能补发任何看似完整的结束标志。
#[tokio::test]
async fn cancelling_with_unsent_data_drops_it() {
    let (tunnel, mut peer) = against_raw(Protocol::Tcp, SECOND).await;
    let body = pattern(65_536, 5);
    let mut accepted = 0;
    while tokio::time::timeout(Duration::from_millis(100), tunnel.write(Bytes::from(body.clone()))).await.is_ok() {
        accepted += body.len();
        assert!(accepted < 64 << 20, "没有反压");
    }
    tunnel.destroy(Fault::plain("取消"));
    assert!(tunnel.write(&b"x"[..]).await.is_err());
    soon(tunnel.closed()).await.unwrap_err();
    let (received, clean) = soon(read_all(&mut peer)).await;
    assert!(!clean && received.len() < accepted);
}

#[tokio::test]
async fn a_finished_tunnel_can_be_left_to_close_by_itself() {
    let (tunnel, mut peer) = against_raw(Protocol::Tcp, SECOND).await;
    peer.write_all(&END_FRAME).await.unwrap();
    peer.flush().await.unwrap();
    tunnel.write(&b"tail"[..]).await.unwrap();
    tunnel.finish();
    assert_eq!(soon(collect(&tunnel)).await.unwrap(), b"");
    drop(tunnel);
    assert_eq!(soon(read_all(&mut peer)).await, ([&data(b"tail")[..], &END_FRAME].concat(), true));
}

#[tokio::test]
async fn settling_discards_input_but_not_forever() {
    let (tunnel, mut peer) = against_raw(Protocol::Tcp, Duration::from_secs(30)).await;
    peer.write_all(&data(b"ignored")).await.unwrap();
    peer.flush().await.unwrap();
    let observer = tunnel.observer();
    soon(tunnel.settle(Duration::from_millis(50))).await;
    assert!(observer.is_closed(), "归还名额之前必须释放 TLS");
    assert_eq!(soon(read_all(&mut peer)).await, (END_FRAME.to_vec(), true));
}

/// 不再等源站发 END 与双向 END 之后排空失败是不同的结局。两种情况下都要等驱动释放连接。
#[tokio::test]
async fn settling_a_channel_waits_for_the_driver_to_release_it() {
    for ended in [true, false] {
        let (tunnel, mut peer) = against_raw(Protocol::Tcp, PATIENCE).await;
        if ended {
            peer.write_all(&END_FRAME).await.unwrap();
            peer.flush().await.unwrap();
            soon(tunnel.ended()).await;
        }
        let observer = tunnel.observer();
        let result = soon(Channel::Tunnel(tunnel).settle(Duration::from_millis(50))).await;
        assert!(observer.is_closed());
        if ended {
            assert_eq!(result.unwrap_err().code(), "ETIMEDOUT");
        } else {
            assert_eq!(result, Ok(()));
        }
        assert_eq!(soon(read_all(&mut peer)).await, (END_FRAME.to_vec(), true));
    }
}

#[tokio::test]
async fn raw_channels_pass_bytes_through_and_half_close() {
    let (local, mut peer) = channel(Protocol::Bridge).await;
    let lifetime = Lifetime { own: SECOND, peer: SECOND };
    let tunnel = Tunnel::start(local, b"early ", Framing::Raw, lifetime).unwrap();
    peer.write_all(b"bytes").await.unwrap();
    peer.shutdown().await.unwrap();
    assert_eq!(soon(collect(&tunnel)).await.unwrap(), b"early bytes");
    tunnel.write(&[0, 1, 2][..]).await.unwrap();
    tunnel.finish();
    assert_eq!(soon(read_all(&mut peer)).await, (vec![0, 1, 2], true));
    assert_eq!(soon(tunnel.closed()).await, Ok(()));
}

#[tokio::test]
async fn only_application_bytes_after_the_handover_are_counted() {
    let (client, server) = tunnels(Protocol::Tcp, SECOND, SECOND).await;
    client.write(&b"open"[..]).await.unwrap();
    server.read_exact(4).await.unwrap();
    server.write(&b"\0welcome"[..]).await.unwrap();
    soon(client.read_exact(1)).await.unwrap();
    client.meter().start();
    client.write(&b"hello"[..]).await.unwrap();
    server.finish();
    assert_eq!(soon(collect(&client)).await.unwrap(), b"welcome");
    client.finish();
    assert_eq!(soon(collect(&server)).await.unwrap(), b"hello");
    assert_eq!((client.meter().up(), client.meter().down()), (5, 7));
}
