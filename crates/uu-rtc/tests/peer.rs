use bytes::Bytes;
use serde_json::json;
use std::time::Duration;
use tokio::{sync::mpsc, time::timeout};
use tokio_util::sync::CancellationToken;
use uu_rtc::{Description, Error, Network, Peer, Route, Side};
use uu_wire::{CHUNK, Frame, Kind};

async fn new(side: Side) -> Peer {
    Peer::new(side, Network::Loopback, &json!({"iceServers":[]}), None)
        .await
        .unwrap()
}

#[tokio::test]
async fn paired_data_only_peers_deliver_all_bytes_in_order_and_close() {
    let (mut client, mut host) = tokio::join!(new(Side::Client), new(Side::Host));
    let outcome = timeout(Duration::from_secs(30), async {
        let (offer, answer) = tokio::try_join!(client.gather(), host.gather())?;
        for description in [&offer, &answer] {
            let m: Vec<_> = description
                .sdp
                .lines()
                .filter(|l| l.starts_with("m="))
                .collect();
            assert_eq!(m, ["m=application 9 UDP/DTLS/SCTP webrtc-datachannel"]);
            assert!(!description.sdp.contains("a=rtpmap"));
            assert!(description.sdp.contains(" 127.0.0.1 "));
        }
        let (a, b) = tokio::try_join!(client.connect(answer), host.connect(offer))?;
        assert_eq!((a, b), (Route::Direct, Route::Direct));
        let stop = CancellationToken::new();
        let (to_a, from_user_a) = mpsc::channel(2);
        let (to_user_a, mut from_a) = mpsc::channel(2);
        let (to_b, from_user_b) = mpsc::channel(2);
        let (to_user_b, mut from_b) = mpsc::channel(2);
        let send = async {
            for id in 1..=192 {
                let frame = Frame {
                    id,
                    kind: Kind::Data(Bytes::from(vec![id as u8; CHUNK])),
                };
                to_a.send(frame).await.unwrap();
            }
            Ok::<_, Error>(())
        };
        let echo = async {
            for id in 1..=192 {
                let msg = from_b.recv().await.unwrap();
                assert_eq!(
                    msg,
                    Frame {
                        id,
                        kind: Kind::Data(Bytes::from(vec![id as u8; CHUNK]))
                    }
                );
                to_b.send(msg).await.unwrap();
            }
            Ok::<_, Error>(())
        };
        let receive = async {
            for id in 1..=192 {
                let msg = from_a.recv().await.unwrap();
                assert_eq!(
                    msg,
                    Frame {
                        id,
                        kind: Kind::Data(Bytes::from(vec![id as u8; CHUNK]))
                    }
                );
            }
            stop.cancel();
            Ok::<_, Error>(())
        };
        tokio::try_join!(
            client.drive(to_user_a, from_user_a, stop.clone()),
            host.drive(to_user_b, from_user_b, stop.clone()),
            send,
            echo,
            receive
        )?;
        Ok::<_, Error>(())
    })
    .await;
    let (a, b) = tokio::join!(client.close(), host.close());
    a.unwrap();
    b.unwrap();
    outcome.unwrap().unwrap();
}

#[tokio::test]
async fn rejects_media_and_unbound_certificate_before_dial() {
    let (mut client, host) = tokio::join!(new(Side::Client), new(Side::Host));
    let (local, mut remote) = tokio::try_join!(client.gather(), host.gather()).unwrap();
    let original = remote.sdp.clone();
    remote.sdp.push_str("m=video 9 RTP/AVP 96\r\n");
    assert!(matches!(
        client.connect(remote).await,
        Err(Error::Description)
    ));
    assert!(matches!(
        client
            .connect(uu_rtc::Description {
                sdp: original,
                certificate: local.certificate
            })
            .await,
        Err(Error::Description)
    ));
    client.close().await.unwrap();
    host.close().await.unwrap();
}

fn split_candidates(description: &mut Description) -> Vec<String> {
    let mut candidates = Vec::new();
    let original = std::mem::take(&mut description.sdp);
    for line in original.lines() {
        if let Some(value) = line.strip_prefix("a=candidate:") {
            candidates.push(value.to_owned());
        } else if line != "a=end-of-candidates" {
            description.sdp.push_str(line);
            description.sdp.push_str("\r\n");
        }
    }
    assert!(!candidates.is_empty());
    candidates
}

#[tokio::test]
async fn incremental_candidates_connect_before_and_after_the_description_and_retire() {
    let (mut client, mut host) = tokio::join!(new(Side::Client), new(Side::Host));
    let (mut offer, mut answer) = tokio::try_join!(client.gather(), host.gather()).unwrap();
    let to_host = split_candidates(&mut offer);
    let to_client = split_candidates(&mut answer);
    let client_sink = client.candidate_sink();
    let host_sink = host.candidate_sink();
    for line in &to_host {
        host_sink.add(line).unwrap();
    }
    let outcome = timeout(Duration::from_secs(10), async {
        let connecting = async { tokio::try_join!(client.connect(answer), host.connect(offer)) };
        tokio::pin!(connecting);
        // Poll both connects until pending, without imposing a scheduling delay.
        tokio::select! {
            biased;
            result = &mut connecting => panic!("unexpected early result: {result:?}"),
            () = std::future::ready(()) => {}
        }
        for line in &to_client {
            client_sink.add(line)?;
            client_sink.clone().add(line)?;
        }
        connecting.await
    })
    .await;
    let (a, b) = tokio::join!(client.close(), host.close());
    a.unwrap();
    b.unwrap();
    assert_eq!(outcome.unwrap().unwrap(), (Route::Direct, Route::Direct));
    assert!(matches!(client_sink.add(&to_client[0]), Err(Error::Closed)));
    assert!(matches!(host_sink.add(&to_host[0]), Err(Error::Closed)));
}

#[tokio::test]
async fn only_trickle_peers_accept_deferred_candidates_and_never_relax_loopback_scope() {
    let (mut client, host) = tokio::join!(new(Side::Client), new(Side::Host));
    let mut answer = host.gather().await.unwrap();
    split_candidates(&mut answer);
    assert!(matches!(
        client
            .connect(Description {
                sdp: answer.sdp.clone(),
                certificate: answer.certificate.clone()
            })
            .await,
        Err(Error::NoRoute)
    ));
    let sink = client.candidate_sink();
    let external = "1 1 udp 2122260223 192.0.2.1 40000 typ host";
    assert!(matches!(sink.add(external), Err(Error::Policy)));
    assert!(matches!(sink.add("invalid"), Err(Error::Description)));
    answer.sdp.push_str(&format!("a=candidate:{external}\r\n"));
    assert!(matches!(client.connect(answer).await, Err(Error::Policy)));
    client.close().await.unwrap();
    host.close().await.unwrap();
}
