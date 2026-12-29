//! 握手、应用协议、期限与关闭。两端都是真实回环套接字。

mod support;

use rustls::{
    HandshakeKind, NamedGroup, ProtocolVersion, ServerConfig, SupportedProtocolVersion,
    crypto::{
        CryptoProvider,
        aws_lc_rs::{default_provider, kx_group},
    },
    pki_types::{CertificateDer, PrivateKeyDer, ServerName, pem::PemObject},
    version::{TLS12, TLS13},
};
use std::{sync::Arc, time::Duration};
use support::*;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    time::{Instant, sleep, timeout},
};
use tokio_rustls::TlsAcceptor;
use wataru_base::{
    Abort, Fault, Result, Target,
    dial::Dial,
    resolve::{Addresses, Lookup, Resolver},
};
use wataru_tls::{
    ClientTls, HANDSHAKE_TIMED_OUT, Protocol, ServerTls, TlsDial, TlsStream, Trust, WebTls, finish, received,
};

/// 可以不符合隧道要求的服务端。
fn acceptor(versions: &[&'static SupportedProtocolVersion], protocols: &[&str]) -> TlsAcceptor {
    acceptor_with(default_provider(), versions, protocols)
}

fn acceptor_with(
    provider: CryptoProvider,
    versions: &[&'static SupportedProtocolVersion],
    protocols: &[&str],
) -> TlsAcceptor {
    let chain = vec![CertificateDer::from_pem_slice(CERT).unwrap()];
    let mut config = ServerConfig::builder_with_provider(Arc::new(provider))
        .with_protocol_versions(versions)
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(chain, PrivateKeyDer::from_pem_slice(KEY).unwrap())
        .unwrap();
    config.alpn_protocols = protocols.iter().map(|name| name.as_bytes().to_vec()).collect();
    Arc::new(config).into()
}

/// 没有重试，也没有别的连接。
async fn no_more_connections(listener: &TcpListener) {
    assert!(timeout(Duration::from_millis(50), listener.accept()).await.is_err());
}

/// 等到对端关闭连接。
async fn released(mut stream: TcpStream) {
    let _ = stream.read_to_end(&mut Vec::new()).await;
}

#[tokio::test]
async fn delivers_tls13_with_the_fixed_algorithms_and_independent_half_closes() {
    let (listener, port) = listen().await;
    for (packet, expected) in [(false, Protocol::Tcp), (true, Protocol::Packet)] {
        let attempt = Attempt { packet, ..Attempt::to(port) };
        let tls = exit();
        let (client, server) = tokio::join!(attempt.dial(), accept(&listener, &tls));
        let (mut client, (mut server, protocol)) = (client.unwrap(), server.unwrap());
        assert_eq!(protocol, expected);
        for stream in [&client, &server] {
            let (tcp, session) = stream.get_ref();
            assert!(tcp.tcp().nodelay().unwrap());
            assert_eq!(session.alpn_protocol(), Some(expected.alpn()));
            assert_eq!(session.protocol_version(), Some(ProtocolVersion::TLSv1_3));
            assert_eq!(
                format!("{:?}", session.negotiated_cipher_suite().unwrap().suite()),
                "TLS13_CHACHA20_POLY1305_SHA256"
            );
            assert_eq!(session.negotiated_key_exchange_group().unwrap().name(), NamedGroup::X25519MLKEM768);
            // 没有 HelloRetryRequest，也没有恢复会话。
            assert_eq!(session.handshake_kind(), Some(HandshakeKind::Full));
        }
        server.write_all(b"reply before request end").await.unwrap();
        server.shutdown().await.unwrap();
        let mut reply = String::new();
        client.read_to_string(&mut reply).await.unwrap();
        assert_eq!(reply, "reply before request end");
        client.write_all(b"request after response end").await.unwrap();
        client.shutdown().await.unwrap();
        let mut request = String::new();
        server.read_to_string(&mut request).await.unwrap();
        assert_eq!(request, "request after response end");
    }
}

/// 旧系统只给出 X25519 的公钥，同时声明支持 P-384。按强度选组会让它每次握手都多一次往返。
#[tokio::test]
async fn peers_without_the_hybrid_group_need_no_extra_round_trip() {
    const SAME: &[&str] = &["wataru/tcp-1"];
    let (listener, port) = listen().await;
    let groups = |kx_groups| CryptoProvider { kx_groups, ..default_provider() };
    let old_client = groups(vec![kx_group::X25519, kx_group::SECP256R1, kx_group::SECP384R1]);
    let client = connector_with(old_client, CA, &[&TLS13], SAME);
    let tls = exit();
    let client = async {
        let stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        client.connect(ServerName::try_from("localhost").unwrap(), stream).await
    };
    let (client, server) = tokio::join!(client, accept(&listener, &tls));
    let ours = server.unwrap().0;
    assert_eq!(ours.get_ref().1.negotiated_key_exchange_group().unwrap().name(), NamedGroup::X25519);
    assert_eq!(ours.get_ref().1.handshake_kind(), Some(HandshakeKind::Full));
    drop(client);

    let server = acceptor_with(groups(vec![kx_group::X25519]), &[&TLS13], SAME);
    let attempt = Attempt::to(port);
    let serve = async { server.accept(listener.accept().await.unwrap().0).await };
    let (ours, server) = tokio::join!(attempt.dial(), serve);
    assert_eq!(ours.unwrap().get_ref().1.handshake_kind(), Some(HandshakeKind::Full));
    drop(server);
}

/// 恢复的会话不核对证书：证书过期或被替换后仍能连上，所以任何一端都不能恢复。
#[tokio::test]
async fn no_session_is_resumed_from_either_end() {
    const SAME: &[&str] = &["wataru/tcp-1"];
    let (listener, port) = listen().await;
    let (strict_client, strict_server) = (ClientTls::new(&Trust::from_pem(CA)), exit());
    // 对端愿意发放票据，也愿意恢复。
    let (eager_client, eager_server) = (connector(CA, &[&TLS13], SAME), acceptor(&[&TLS13], SAME));
    let attempt = Attempt::to(port);
    for (ours, theirs, second) in
        [(true, false, HandshakeKind::Full), (false, true, HandshakeKind::Full), (false, false, HandshakeKind::Resumed)]
    {
        for expected in [HandshakeKind::Full, second] {
            let client = async {
                if ours {
                    return attempt.dial_with(&strict_client).await.unwrap();
                }
                let stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
                let name = ServerName::try_from("localhost").unwrap();
                TlsStream::from(eager_client.connect(name, wataru_tls::Transport::from(stream)).await.unwrap())
            };
            let server = async {
                if theirs {
                    return accept(&listener, &strict_server).await.unwrap().0;
                }
                let stream = wataru_tls::Transport::from(listener.accept().await.unwrap().0);
                TlsStream::from(eager_server.accept(stream).await.unwrap())
            };
            let (mut client, mut server) = tokio::join!(client, server);
            // 票据紧跟在握手之后，读到数据时已经收下。
            server.write_all(b"x").await.unwrap();
            server.flush().await.unwrap();
            client.read_exact(&mut [0]).await.unwrap();
            assert_eq!(client.get_ref().1.handshake_kind(), Some(expected), "{ours} {theirs}");
        }
    }
}

#[tokio::test]
async fn sends_the_identity_as_sni_unless_it_is_an_address() {
    let (listener, port) = listen().await;
    let tls = exit();
    for (name, sni) in [("localhost", Some("localhost")), ("127.0.0.1", None), ("::1", None), ("[::1]", None)] {
        let attempt = Attempt { name, ..Attempt::to(port) };
        let (client, server) = tokio::join!(attempt.dial(), accept(&listener, &tls));
        client.unwrap();
        let TlsStream::Server(server) = server.unwrap().0 else { unreachable!() };
        assert_eq!(server.get_ref().1.server_name(), sni);
    }
    // 不能作为主机身份的名称不建立连接。
    for name in ["", "fe80::1%eth0", "[127.0.0.1]", "127.1", "0x7f000001", "未分配\u{378}.test", "a b", "localhost.."]
    {
        assert_eq!(Attempt { name, ..Attempt::to(port) }.outcome().await, "ERR_TLS_CERT_ALTNAME_INVALID");
    }
    no_more_connections(&listener).await;
}

#[tokio::test]
async fn an_untrusted_server_gets_no_application_data() {
    let cases = [
        ("localhost", WRONG_CA, CERT, "UNABLE_TO_VERIFY_LEAF_SIGNATURE"),
        ("not-localhost.invalid", CA, CERT, "ERR_TLS_CERT_ALTNAME_INVALID"),
        ("localhost", CA, EXPIRED_CERT, "CERT_HAS_EXPIRED"),
    ];
    for (name, trust, certificate, code) in cases {
        let (listener, port) = listen().await;
        let tls = ServerTls::new(certificate, KEY).unwrap();
        let attempt = Attempt { name, trust: Trust::from_pem(trust), ..Attempt::to(port) };
        let (client, server) = tokio::join!(attempt.outcome(), accept(&listener, &tls));
        assert_eq!(client, code);
        // 握手没有完成，出口看不到任何应用字节。
        assert!(server.is_err());
    }
}

#[tokio::test]
async fn a_server_without_the_protocol_is_refused_after_one_attempt() {
    for (versions, protocols, code) in [
        (&[&TLS13][..], &[][..], "ERR_TUNNEL_ALPN"),
        (&[&TLS13], &["wataru/tcp-2"], "ERR_TUNNEL_ALPN"),
        (&[&TLS13], &["wataru/packet-2"], "ERR_TUNNEL_ALPN"),
        (&[&TLS13], &["wataru/local-1"], "ERR_TUNNEL_ALPN"),
        (&[&TLS12], &["wataru/tcp-1"], "ERR_SSL_TLSV1_ALERT_PROTOCOL_VERSION"),
    ] {
        let (listener, port) = listen().await;
        let acceptor = acceptor(versions, protocols);
        for packet in [false, true] {
            let serve = async {
                let mut bytes = Vec::new();
                if let Ok(mut stream) = acceptor.accept(listener.accept().await.unwrap().0).await {
                    let _ = stream.read_to_end(&mut bytes).await;
                }
                bytes
            };
            let attempt = Attempt { packet, ..Attempt::to(port) };
            let (outcome, bytes) = tokio::join!(attempt.outcome(), serve);
            assert_eq!(outcome, code, "{protocols:?}");
            assert_eq!(bytes, b"");
        }
        no_more_connections(&listener).await;
    }
}

/// 对端只提供另一种用途时握手失败，不会改用它。
#[tokio::test]
async fn the_other_tunnel_protocol_is_never_used_instead() {
    for (packet, offered) in [(true, "wataru/tcp-1"), (false, "wataru/packet-1")] {
        let (listener, port) = listen().await;
        let acceptor = acceptor(&[&TLS13], &[offered]);
        let serve = async { acceptor.accept(listener.accept().await.unwrap().0).await.is_err() };
        let attempt = Attempt { packet, ..Attempt::to(port) };
        let (outcome, refused) = tokio::join!(attempt.outcome(), serve);
        assert_eq!((outcome.as_str(), refused), ("ERR_TUNNEL_ALPN", true), "{offered}");
        no_more_connections(&listener).await;
    }
}

#[tokio::test]
async fn peers_that_break_off_or_do_not_speak_tls() {
    const CLOSED: &str = "ECONNRESET";
    const NOT_TLS: &str = "ERR_SSL_WRONG_VERSION_NUMBER";
    for (case, listens, reply, reset, code) in [
        ("立即关闭", false, &[][..], false, CLOSED),
        ("收到首个报文后关闭", true, &[], false, CLOSED),
        ("复位", true, &[], true, CLOSED),
        ("致命的 close_notify", true, &[21, 3, 3, 0, 2, 2, 0], false, CLOSED),
        ("明文服务", true, b"HTTP/1.1 400 Bad Request\r\n\r\n", false, NOT_TLS),
        ("旧协议的应答", true, &[3, 0, 0, 0, 0], false, NOT_TLS),
        ("握手失败告警", true, &[21, 3, 3, 0, 2, 2, 40], false, "ERR_SSL_SSL/TLS_ALERT_HANDSHAKE_FAILURE"),
    ] {
        let (listener, port) = listen().await;
        let serve = async {
            let (mut stream, _) = listener.accept().await.unwrap();
            if listens {
                let mut hello = [0; 4096];
                assert!(stream.read(&mut hello).await.unwrap() > 0);
                // 首个字节是握手记录，绝不先发别的内容。
                assert_eq!(hello[0], 0x16);
            }
            stream.write_all(reply).await.unwrap();
            if reset {
                wataru_base::sock::reset(stream, false);
            }
        };
        let attempt = Attempt::to(port);
        let (client, ()) = tokio::join!(attempt.dial(), serve);
        let fault = client.unwrap_err();
        assert_eq!(fault.code(), code, "{case}: {fault}");
        if code == CLOSED {
            assert_eq!(fault.to_string(), "TLS 握手完成前连接已关闭");
        }
        no_more_connections(&listener).await;
    }
}

#[tokio::test]
async fn one_deadline_covers_resolution_connection_and_handshake() {
    let (listener, port) = listen().await;
    let attempt = Attempt::to(port);
    let silent = async {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut first = [0];
        stream.read_exact(&mut first).await.unwrap();
        // 已经收到首个报文，此后不应答，期限随即到来。
        tokio::time::pause();
        // 到期后连接随即释放。
        released(stream).await;
        first
    };
    let (client, first) = tokio::join!(attempt.dial(), silent);
    tokio::time::resume();
    assert_eq!(first, [0x16]);
    let fault = client.unwrap_err();
    assert_eq!((fault.code(), fault.to_string().as_str()), ("ETIMEDOUT", "TLS 建连超时（5000ms）"));

    let resolver = Resolver::with_lookup(Duration::ZERO, |_, _| {
        std::thread::sleep(Duration::from_millis(300));
        Ok(vec!["127.0.0.1:0".parse().unwrap()])
    });
    let (target, signal) = (Target::new("slow.test", port), Abort::new());
    let dial =
        Dial { target: &target, timeout: Duration::from_millis(50), resolver: &resolver, avoid: None, signal: &signal };
    let tls = ClientTls::new(&Trust::from_pem(CA));
    let fault = TlsDial { dial, name: "localhost", tls: &tls, packet: false }.connect().await.unwrap_err();
    // 解析中到期同样是建连超时，选路可以换线。
    assert_eq!((fault.code(), fault.stage.as_deref()), ("ETIMEDOUT", None));
    assert_eq!(fault.to_string(), "TLS 建连超时（50ms）");
}

#[tokio::test(start_paused = true)]
async fn an_answer_at_the_tls_deadline_cannot_start_tcp() {
    struct Late;
    impl Lookup for Late {
        async fn resolve(&self, _: &str, _: &Abort, _: wataru_base::clock::Tick) -> Result<Addresses> {
            sleep(LIMIT).await;
            Ok(vec!["127.0.0.1:0".parse().unwrap()])
        }
    }

    let (listener, port) = listen().await;
    let target = Target::new("late.test", port);
    let dial = Dial { target: &target, timeout: LIMIT, resolver: &Late, avoid: None, signal: &Abort::new() };
    let tls = ClientTls::new(&Trust::from_pem(CA));
    let fault = TlsDial { dial, name: "localhost", tls: &tls, packet: false }.connect().await.unwrap_err();
    no_more_connections(&listener).await;
    assert_eq!(fault, Fault::timed_out("TLS 建连超时（5000ms）"));
}

#[tokio::test]
async fn cancellation_returns_its_reason_and_releases_the_peer() {
    let (listener, port) = listen().await;
    let attempt = Attempt::to(port);
    let reason = Fault::aborted("cancel TLS handshake");
    let serve = async {
        let (mut stream, _) = listener.accept().await.unwrap();
        assert!(stream.read(&mut [0; 16]).await.unwrap() > 0);
        attempt.signal.abort(reason.clone());
        released(stream).await;
    };
    let (client, ()) = tokio::join!(attempt.dial(), serve);
    assert_eq!(client.unwrap_err(), reason);

    // 已取消的信号不建立连接，解析期间的取消也不会丢失。
    assert_eq!(attempt.dial().await.unwrap_err(), reason);
    let signal = Abort::new();
    let during = signal.clone();
    let cancelled = reason.clone();
    let resolver = Resolver::with_lookup(Duration::ZERO, move |_, _| {
        during.abort(cancelled.clone());
        Ok(vec!["127.0.0.1:0".parse().unwrap()])
    });
    let target = Target::new("cancel-lookup.test", port);
    let dial = Dial { target: &target, timeout: LIMIT, resolver: &resolver, avoid: None, signal: &signal };
    let tls = ClientTls::new(&Trust::from_pem(CA));
    let result = TlsDial { dial, name: "localhost", tls: &tls, packet: false }.connect().await;
    assert_eq!(result.unwrap_err(), reason);
    no_more_connections(&listener).await;
}

#[tokio::test]
async fn a_delivered_connection_outlives_the_dialing_limits() {
    let (listener, port) = listen().await;
    let tls = exit();
    let attempt = Attempt::to(port);
    let (client, server) = tokio::join!(attempt.dial(), accept(&listener, &tls));
    let (mut client, (mut server, _)) = (client.unwrap(), server.unwrap());
    attempt.signal.abort(Fault::aborted("dial ownership has ended"));
    // 越过拨号和握手两端的全部期限。
    tokio::time::pause();
    sleep(Duration::from_secs(60)).await;
    tokio::time::resume();
    client.write_all(b"still alive").await.unwrap();
    client.flush().await.unwrap();
    let mut received = [0; 11];
    server.read_exact(&mut received).await.unwrap();
    assert_eq!(&received, b"still alive");
}

/// 握手之后的读取。没有 `close_notify` 的结束仍是结束，只有断线才用线路故障码。
#[tokio::test]
async fn reads_after_the_handshake_tell_endings_from_damage() {
    let (listener, port) = listen().await;
    let tls = exit();
    let garbled = [&[23, 3, 3, 0, 32][..], &[7; 32]].concat();
    for (case, sent, reset, expected) in [
        ("只有 FIN", &[][..], false, Ok(0)),
        ("记录中途结束", &garbled[..9], false, Ok(0)),
        ("复位", &[], true, Err("ECONNRESET")),
        ("不能解密的记录", &garbled, false, Err("ERR_SSL_DECRYPTION_FAILED_OR_BAD_RECORD_MAC")),
        ("明文", b"HTTP/1.1 400 Bad Request\r\n\r\n", false, Err("ERR_SSL_BAD_RECORD_TYPE")),
    ] {
        let attempt = Attempt::to(port);
        let (client, server) = tokio::join!(attempt.dial(), accept(&listener, &tls));
        let TlsStream::Server(server) = server.unwrap().0 else { unreachable!() };
        let mut tcp = server.into_inner().0.into_tcp();
        tcp.write_all(sent).await.unwrap();
        if reset {
            wataru_base::sock::reset(tcp, false);
        } else {
            drop(tcp);
        }
        let outcome = received(client.unwrap().read(&mut [0; 16]).await);
        assert_eq!(outcome.as_ref().map(|count| *count).map_err(|fault| fault.code()), expected, "{case}");
    }
}

#[tokio::test]
async fn writes_are_taken_whole_even_when_the_peer_is_not_reading() {
    let (listener, port) = listen().await;
    let tls = exit();
    let attempt = Attempt::to(port);
    let (client, server) = tokio::join!(attempt.dial(), accept(&listener, &tls));
    let (mut client, (mut server, _)) = (client.unwrap(), server.unwrap());
    let block = vec![7; 16 * 1024 * 1024];
    // 对端都不读取。只接收一部分的话，取消后再写控制帧会破坏分帧。
    for stream in [&mut client, &mut server] {
        assert_eq!(timeout(LIMIT, stream.write(&block)).await.unwrap().unwrap(), block.len());
    }
}

#[tokio::test]
async fn an_entrance_refuses_clients_without_the_protocol() {
    let (listener, port) = listen().await;
    let tls = exit();
    for (versions, protocols, code) in [
        (&[&TLS13][..], &[][..], "ERR_TUNNEL_ALPN"),
        (&[&TLS13], &["wataru/tcp-2"], "ERR_TUNNEL_ALPN"),
        (&[&TLS13], &["wataru/packet-2"], "ERR_TUNNEL_ALPN"),
        (&[&TLS13], &["wataru/local-1"], "ERR_TUNNEL_ALPN"),
        (&[&TLS12], &["wataru/tcp-1"], "ERR_SSL_UNSUPPORTED_PROTOCOL"),
    ] {
        let connector = connector(CA, versions, protocols);
        let client = async {
            let stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
            let name = ServerName::try_from("localhost").unwrap();
            // 握手可能先在客户端一侧完成，随后只会看到关闭。
            if let Ok(mut stream) = connector.connect(name, stream).await {
                let mut bytes = Vec::new();
                let _ = stream.read_to_end(&mut bytes).await;
                assert!(bytes.is_empty());
            }
        };
        let (server, ()) = tokio::join!(accept(&listener, &tls), client);
        let fault = server.unwrap_err();
        assert_eq!(fault.code(), code, "{protocols:?}: {fault}");
        if code == "ERR_TUNNEL_ALPN" {
            assert_eq!(fault.to_string(), "客户端未协商所需应用协议");
        }
    }
}

#[tokio::test]
async fn an_entrance_never_answers_other_protocols() {
    for request in [&[5, 1, 0, 5, 1][..], b"GET / HTTP/1.1\r\n\r\n", &[3], &[21, 3, 3, 0, 2, 2, 40]] {
        let (mut client, server) = pair().await;
        client.write_all(request).await.unwrap();
        let tls = exit();
        let (result, reply) = tokio::join!(tls.accept(server), async {
            let mut reply = Vec::new();
            // 以 FIN 正常结束，不发送 RST。
            client.read_to_end(&mut reply).await.unwrap();
            reply
        });
        assert_eq!(result.unwrap_err().code(), "ERR_SSL_WRONG_VERSION_NUMBER");
        assert_eq!(reply, b"");
    }
}

#[tokio::test]
async fn an_entrance_releases_clients_that_leave_during_the_handshake() {
    let (listener, port) = listen().await;
    let capture = async {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut hello = vec![0; 4096];
        let length = stream.read(&mut hello).await.unwrap();
        hello.truncate(length);
        hello
    };
    let attempt = Attempt::to(port);
    let (_, hello) = tokio::join!(attempt.dial(), capture);
    let tls = exit();
    for sent in [&[][..], &hello[..20], &hello] {
        let (mut client, server) = pair().await;
        client.write_all(sent).await.unwrap();
        client.shutdown().await.unwrap();
        // 不等到握手期限。
        let fault = timeout(LIMIT, tls.accept(server)).await.unwrap().unwrap_err();
        assert_eq!(fault.code(), "ECONNRESET", "{} 字节", sent.len());
    }
}

#[tokio::test(start_paused = true)]
async fn the_handshake_limit_is_absolute() {
    for drip in [false, true] {
        let (mut client, server) = pair().await;
        let started = Instant::now();
        let tls = exit();
        let slow = async {
            for byte in [0x16, 3, 1, 2, 0, 1] {
                sleep(Duration::from_secs(10)).await;
                if drip && client.write_all(&[byte]).await.is_err() {
                    break;
                }
            }
        };
        let limited = async {
            let fault = tls.accept(server).await.unwrap_err();
            (fault.code().to_owned(), started.elapsed())
        };
        let (limited, ()) = tokio::join!(limited, slow);
        // 陆续到达的数据不延长期限。
        assert_eq!(limited, (HANDSHAKE_TIMED_OUT.to_owned(), Duration::from_secs(30)));
        released(client).await;
    }
}

#[tokio::test]
async fn websites_may_use_tls12_but_must_prove_their_name() {
    let web = WebTls::new(&Trust::from_pem(CA));
    for version in [&TLS12, &TLS13] {
        let acceptor = acceptor(&[version], &[]);
        for (name, expected) in
            [("localhost", "OK"), ("127.0.0.1", "OK"), ("other.test", "ERR_TLS_CERT_ALTNAME_INVALID")]
        {
            // 目标 TLS 运行在代理连接之内，不一定是套接字。
            let (inner, outer) = tokio::io::duplex(4096);
            let (client, server) = tokio::join!(web.connect(inner, name), acceptor.accept(outer));
            let outcome = client.as_ref().map_or_else(|fault| fault.code(), |_| "OK");
            assert_eq!(outcome, expected, "{version:?} {name}");
            if let (Ok(mut client), Ok(mut server)) = (client, server) {
                assert_eq!(client.get_ref().1.handshake_kind(), Some(HandshakeKind::Full));
                server.write_all(b"page").await.unwrap();
                server.shutdown().await.unwrap();
                let mut page = String::new();
                client.read_to_string(&mut page).await.unwrap();
                assert_eq!(page, "page");
            }
        }
    }
    let (inner, outer) = tokio::io::duplex(4096);
    drop(outer);
    assert_eq!(web.connect(inner, "localhost").await.unwrap_err().code(), "ECONNRESET");
    let (inner, outer) = tokio::io::duplex(4096);
    let public = WebTls::new(&Trust::bundled());
    let (client, _) = tokio::join!(public.connect(inner, "localhost"), acceptor(&[&TLS13], &[]).accept(outer));
    assert_eq!(client.unwrap_err().code(), "UNABLE_TO_VERIFY_LEAF_SIGNATURE");
}

#[tokio::test]
async fn finishing_delivers_the_last_bytes_before_closing() {
    let (listener, port) = listen().await;
    let tls = exit();
    let attempt = Attempt::to(port);
    let (client, server) = tokio::join!(attempt.dial(), accept(&listener, &tls));
    let (mut client, (server, _)) = (client.unwrap(), server.unwrap());
    // 对端抢先发送的数据还没有读，不能因此复位掉最后的应答。
    client.write_all(&[1; 65_536]).await.unwrap();
    client.flush().await.unwrap();
    finish(server, b"refused").await;
    let mut reply = Vec::new();
    client.read_to_end(&mut reply).await.unwrap();
    assert_eq!(reply, b"refused");
}
