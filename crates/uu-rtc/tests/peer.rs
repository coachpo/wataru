use serde_json::json;
use uu_rtc::{Error, Network, Peer};

async fn new() -> Peer {
    Peer::new(Network::Loopback, &json!({"iceServers":[]}), None)
        .await
        .unwrap()
}

const FP: &str = "00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF";

fn offer() -> String {
    format!(
        "v=0\r\na=group:BUNDLE 0 1 2\r\na=ice-ufrag:viewer\r\na=ice-pwd:secret-for-this-offer-only\r\na=fingerprint:sha-256 {FP}\r\n\
             m=audio 9 UDP/TLS/RTP/SAVPF 111\r\na=mid:0\r\n\
             m=video 9 UDP/TLS/RTP/SAVPF 96 97\r\na=mid:1\r\n\
             m=application 9 UDP/DTLS/SCTP webrtc-datachannel\r\na=mid:2\r\na=setup:actpass\r\na=sctp-port:5000\r\n"
    )
}

#[tokio::test]
async fn negotiated_mid_and_only_data_active_even_with_media_offered() {
    let mut host = new().await;
    let answer = host.answer(&offer()).await.unwrap();
    assert_eq!((answer.index, answer.mid.as_str()), (2, "2"));
    let lines = answer.sdp.lines().collect::<Vec<_>>();
    assert_eq!(
        lines
            .iter()
            .copied()
            .filter(|l| l.starts_with("m="))
            .collect::<Vec<_>>(),
        [
            "m=audio 0 UDP/TLS/RTP/SAVPF 111",
            "m=video 0 UDP/TLS/RTP/SAVPF 96 97",
            "m=application 9 UDP/DTLS/SCTP webrtc-datachannel"
        ]
    );
    assert!(lines.contains(&"a=group:BUNDLE 2"));
    assert!(lines.contains(&"a=setup:passive"));
    assert!(lines.contains(&"a=max-message-size:262144"));
    assert!(
        lines
            .iter()
            .any(|l| l.starts_with("a=fingerprint:sha-256 ") && !l.ends_with(FP))
    );
    assert!(!answer.sdp.contains("x-uu-transport-cert"));
    assert!(matches!(host.connect().await, Err(Error::NoRoute)));
    host.close().await.unwrap();
}

#[tokio::test]
async fn require_one_application_with_unambiguous_dtls_binding() {
    let mut host = new().await;
    for sdp in [
        offer().replace(FP, "00:01"),
        offer().replace("a=fingerprint:", "a=unused:"),
        offer().replace("m=application", "m=video"),
        offer().replace("actpass", "passive"),
        offer().replace("mid:2", "mid:0"),
        format!("{}a=sctp-port:5001\r\n", offer()),
        format!(
            "{}m=application 9 UDP/DTLS/SCTP webrtc-datachannel\r\na=mid:3\r\n",
            offer()
        ),
    ] {
        assert!(matches!(host.answer(&sdp).await, Err(Error::Description)));
    }
    host.close().await.unwrap();
}

#[tokio::test]
async fn trickle_ignores_unsupported_candidates_and_enforces_scope() {
    let mut host = new().await;
    let external = "1 1 udp 2122260223 192.0.2.1 40000 typ host";
    assert!(matches!(
        host.answer(&format!("{}a=candidate:{external}\r\n", offer()))
            .await,
        Err(Error::Policy)
    ));
    let mut answer = host.answer(&offer()).await.unwrap();
    let line = answer.candidates.recv().await.unwrap();
    assert!(!answer.sdp.contains("a=end-of-candidates"));
    let sink = host.candidate_sink();
    sink.add(&line).unwrap();
    sink.clone().add(&line).unwrap();
    sink.add("1 1 tcp 123 127.0.0.1 9 typ host tcptype active")
        .unwrap();
    sink.add("2 1 udp 123 browser.local 44567 typ host")
        .unwrap();
    assert!(matches!(sink.add(external), Err(Error::Policy)));
    assert!(sink.add("invalid").is_err());
    host.close().await.unwrap();
    assert!(matches!(sink.add(&line), Err(Error::Closed)));
}

#[tokio::test]
async fn mac_tool_trickles_via_inactive_audio_bundle_tag() {
    // All candidate events in the Mac mapping session address the BUNDLE
    // tag, not the application MID. Only data is allowed to carry traffic.
    let offer = offer().replace(
        "a=mid:0\r\n",
        "a=mid:0\r\na=rtcp-mux\r\na=rtpmap:111 opus/48000/2\r\na=recvonly\r\n",
    );
    let mut host = new().await;
    let mut answer = host.answer(&offer).await.unwrap();
    assert_eq!((answer.index, answer.mid.as_str()), (0, "0"));
    assert!(answer.sdp.contains("a=group:BUNDLE 0 2\r\n"));
    let sections = answer.sdp.split("\r\nm=").collect::<Vec<_>>();
    assert_eq!(sections.len(), 4);
    assert!(sections[1].starts_with("audio 9 UDP/TLS/RTP/SAVPF 111"));
    assert!(sections[1].contains("a=inactive\r\n"));
    assert!(sections[2].starts_with("video 0 "));
    assert!(sections[3].starts_with("application 9 "));
    assert!(!answer.sdp.contains("a=send") && !answer.sdp.contains("a=recv"));
    assert!(!answer.sdp.contains("a=candidate:"));
    assert!(
        answer
            .candidates
            .recv()
            .await
            .unwrap()
            .contains(" typ host")
    );
    host.close().await.unwrap();
}
