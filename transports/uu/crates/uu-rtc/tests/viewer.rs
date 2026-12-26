//! Both roles over loopback ICE, without signaling or an account.
use bytes::Bytes;
use serde_json::json;
use std::time::Duration;
use tokio::{sync::mpsc, time::timeout};
use tokio_util::sync::CancellationToken;
use uu_rtc::{CandidateSink, Error, Network, Peer, Route, Viewer};
use uu_wire::{Command, Frame, Key, Reply, Request, Target};

const LIMIT: Duration = Duration::from_secs(10);

async fn endpoints() -> (Viewer, Peer) {
    let ice = json!({"iceServers":[]});
    (
        Viewer::new(Network::Loopback, &ice, None).await.unwrap(),
        Peer::new(Network::Loopback, &ice, None).await.unwrap(),
    )
}

fn trickle(mut from: mpsc::Receiver<String>, to: CandidateSink) {
    tokio::spawn(async move {
        while let Some(line) = from.recv().await {
            if to.add(&line).is_err() {
                break;
            }
        }
    });
}

fn key() -> Key {
    Key::numeric(9, 1, 1)
}

#[tokio::test]
async fn routing_hints_only_include_permitted_servers_without_credentials() {
    let config = json!({"iceServers":[
        {"urls":"stun:127.0.0.2:3478"},
        {"urls":"turn:127.0.0.3:3478?transport=tcp","username":"user","credential":"private"}
    ]});
    let viewer = Viewer::new(Network::Loopback, &config, None).await.unwrap();
    assert_eq!(&*viewer.outside().borrow(), &["127.0.0.2", "127.0.0.3"]);
    viewer.close().await.unwrap();
    let relay = json!({"iceServers":config["iceServers"],"force_relay":true});
    let viewer = Viewer::new(Network::Loopback, &relay, None).await.unwrap();
    assert_eq!(&*viewer.outside().borrow(), &["127.0.0.3"]);
    viewer.close().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn carries_mapping_frames_between_both_roles_over_one_data_section() {
    let (mut viewer, mut host) = endpoints().await;
    let outside = viewer.outside();
    assert!(outside.borrow().is_empty());
    let offer = viewer.offer().await.unwrap();
    assert_eq!((offer.mid.as_str(), offer.index), ("0", 0));
    let media: Vec<_> = offer.sdp.lines().filter(|l| l.starts_with("m=")).collect();
    assert_eq!(media, ["m=application 9 UDP/DTLS/SCTP webrtc-datachannel"]);
    assert!(offer.sdp.contains("a=setup:actpass\r\n") && !offer.sdp.contains("a=candidate:"));
    let answer = host.answer(&offer.sdp).await.unwrap();
    trickle(offer.candidates, host.candidate_sink());
    trickle(answer.candidates, viewer.candidate_sink());
    let (a, b) = timeout(LIMIT, async {
        tokio::join!(viewer.connect(&answer.sdp), host.connect())
    })
    .await
    .unwrap();
    assert_eq!((a.unwrap(), b.unwrap()), (Route::Direct, Route::Direct));
    assert_eq!(*viewer.route().borrow(), Route::Direct);
    assert_eq!(&*outside.borrow(), &["127.0.0.1"]);

    let stop = CancellationToken::new();
    let (to_host, commands) = mpsc::channel::<Frame<Command>>(4);
    let (replies, mut from_host) = mpsc::channel::<Frame<Reply>>(4);
    let (to_viewer, out) = mpsc::channel::<Frame<Reply>>(4);
    let (requests, mut from_viewer) = mpsc::channel::<Frame<Request>>(4);
    let script = async {
        let target = Target {
            host: "127.0.0.1".into(),
            port: 57723,
        };
        let send = |kind| to_host.send(Frame { key: key(), kind });
        send(Command::Syn(target.clone())).await.unwrap();
        let syn = from_viewer.recv().await.unwrap();
        assert!(syn.key == key());
        assert!(matches!(syn.kind, Request::Syn(Ok(t)) if t == target));
        let reply = |kind| to_viewer.send(Frame { key: key(), kind });
        reply(Reply::SynAck(Ok(()))).await.unwrap();
        assert_eq!(from_host.recv().await.unwrap().kind, Reply::SynAck(Ok(())));
        let block = Bytes::from(vec![0xa5; uu_wire::CHUNK]);
        send(Command::Data(block.clone())).await.unwrap();
        let Request::Data(data) = from_viewer.recv().await.unwrap().kind else {
            panic!("expected DATA")
        };
        assert!(data == block);
        reply(Reply::Data(block.clone())).await.unwrap();
        assert!(from_host.recv().await.unwrap().kind == Reply::Data(block));
        send(Command::Fin).await.unwrap();
        assert!(matches!(
            from_viewer.recv().await.unwrap().kind,
            Request::Fin
        ));
        stop.cancel();
    };
    {
        let sessions = async {
            tokio::join!(
                viewer.drive(replies, commands, stop.clone()),
                host.drive(requests, out, stop.clone())
            )
        };
        tokio::pin!(sessions);
        timeout(LIMIT, async {
            tokio::select! {
                ended=&mut sessions=>panic!("a session ended early: {ended:?}"),
                _=script=>{}
            }
        })
        .await
        .unwrap();
        let (viewing, hosting) = timeout(LIMIT, sessions).await.unwrap();
        viewing.unwrap();
        hosting.unwrap();
    }
    let (a, b) = tokio::join!(viewer.close(), host.close());
    a.unwrap();
    b.unwrap();
}

#[tokio::test]
async fn uncredited_upload_wakes_after_split_messages_and_cancels_both_drivers() {
    let (mut viewer, mut host) = endpoints().await;
    let offer = viewer.offer().await.unwrap();
    let answer = host.answer(&offer.sdp).await.unwrap();
    let limit = 4096;
    let sdp = answer.sdp.replace(
        &format!("a=max-message-size:{}", uu_wire::MAX_MESSAGE),
        &format!("a=max-message-size:{limit}"),
    );
    trickle(offer.candidates, host.candidate_sink());
    trickle(answer.candidates, viewer.candidate_sink());
    let (a, b) = timeout(LIMIT, async {
        tokio::join!(viewer.connect(&sdp), host.connect())
    })
    .await
    .unwrap();
    assert_eq!((a.unwrap(), b.unwrap()), (Route::Direct, Route::Direct));
    let stop = CancellationToken::new();
    let (write, commands) = mpsc::channel::<Frame<Command>>(1);
    let (replies, mut read) = mpsc::channel::<Frame<Reply>>(1);
    let (reply, out) = mpsc::channel::<Frame<Reply>>(1);
    let (requests, mut incoming) = mpsc::channel::<Frame<Request>>(1);
    let scenario = async {
        let target = Target {
            host: "127.0.0.1".into(),
            port: 57723,
        };
        let send = |kind| write.send(Frame { key: key(), kind });
        send(Command::SynWithCredit(target)).await.unwrap();
        assert!(matches!(
            incoming.recv().await.unwrap().kind,
            Request::SynWithCredit(_)
        ));
        reply
            .send(Frame {
                key: key(),
                kind: Reply::SynAck(Ok(())),
            })
            .await
            .unwrap();
        assert_eq!(read.recv().await.unwrap().kind, Reply::SynAck(Ok(())));

        let bytes = 64 * uu_wire::CHUNK;
        let source: Vec<_> = (0..bytes).map(|i| (i % 251) as u8).collect();
        let sender = async {
            for block in source.chunks(uu_wire::CHUNK) {
                send(Command::Data(Bytes::copy_from_slice(block)))
                    .await
                    .unwrap();
            }
            send(Command::Fin).await.unwrap();
        };
        let receiver = async {
            let mut actual = Vec::new();
            loop {
                match incoming.recv().await.unwrap().kind {
                    Request::Data(data) => {
                        assert!(!data.is_empty() && data.len() < limit);
                        actual.extend_from_slice(&data);
                    }
                    Request::Fin => break,
                    _ => panic!("unexpected second SYN"),
                }
            }
            assert!(actual == source);
        };
        tokio::join!(sender, receiver);
        stop.cancel();
    };
    timeout(LIMIT, async {
        let ((), view, peer) = tokio::join!(
            scenario,
            viewer.drive(replies, commands, stop.clone()),
            host.drive(requests, out, stop.clone()),
        );
        view.unwrap();
        peer.unwrap();
    })
    .await
    .unwrap();
    let (a, b) = tokio::join!(viewer.close(), host.close());
    a.unwrap();
    b.unwrap();
}

#[tokio::test]
async fn the_viewer_only_connects_to_the_certificate_named_in_the_answer() {
    let (mut viewer, mut host) = endpoints().await;
    let offer = viewer.offer().await.unwrap();
    let answer = host.answer(&offer.sdp).await.unwrap();
    trickle(offer.candidates, host.candidate_sink());
    trickle(answer.candidates, viewer.candidate_sink());
    let line = answer
        .sdp
        .lines()
        .find(|l| l.starts_with("a=fingerprint:"))
        .unwrap();
    let other = format!("a=fingerprint:sha-256 {}", ["00"; 32].join(":"));
    let forged = answer.sdp.replace(line, &other);
    let result = timeout(LIMIT, async {
        tokio::select! {
            result=viewer.connect(&forged)=>result,
            // The host may notice the alert first, but must not succeed.
            result=host.connect()=>{
                assert!(result.is_err());
                viewer.connect(&forged).await
            }
        }
    })
    .await
    .unwrap();
    assert!(matches!(result, Err(Error::Dtls)));
    let _ = tokio::join!(viewer.close(), host.close());
}

#[tokio::test]
async fn an_answer_must_match_the_single_data_section_offered() {
    let (mut viewer, mut host) = endpoints().await;
    let offer = viewer.offer().await.unwrap();
    let answer = host.answer(&offer.sdp).await.unwrap().sdp;
    let audio = "m=audio 9 UDP/TLS/RTP/SAVPF 111\r\na=mid:1\r\n";
    for bad in [
        String::new(),
        answer.replace("m=application 9", "m=application 0"),
        answer.replace("m=application", "m=video"),
        answer.replace("a=mid:0", "a=mid:1"),
        answer.replace("a=setup:passive", "a=setup:actpass"),
        answer.replace("a=setup:passive", "a=setup:holdconn"),
        answer.replace("a=setup:passive\r\n", ""),
        answer.replace("a=setup:passive", "a=setup:active\r\na=setup:passive"),
        answer.replace("a=fingerprint:", "a=unused:"),
        answer.replace("a=sctp-port:5000", "a=sctp-port:0"),
        format!("{answer}{audio}"),
        format!("{answer}a=ice-ufrag:second\r\n"),
    ] {
        assert!(matches!(
            viewer.connect(&bad).await,
            Err(Error::Description)
        ));
    }
    // Without trickle, an answer that lists no candidate cannot connect.
    let active = answer.replace("a=setup:passive", "a=setup:active");
    assert!(matches!(viewer.connect(&active).await, Err(Error::NoRoute)));
    assert!(matches!(viewer.connect(&answer).await, Err(Error::NoRoute)));
    let _ = tokio::join!(viewer.close(), host.close());
}
