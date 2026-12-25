//! 只终止 TLS 的扩展对端。Swift 的通道测试靠它看到扩展发出的每个字节，并决定回答什么。

mod support;

use serde_json::{Value, json};
use std::{fs, time::Duration};
use support::{LAB, Running, Stage, decode, dial};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
    process::Command,
};
use tokio_rustls::client::TlsStream;
use twinferry_base::sock::reset;
use twinferry_lab::{soon, until};

struct Peer {
    process: Running,
    tls: TlsStream<TcpStream>,
    token: Vec<u8>,
}

async fn connect(stage: &Stage) -> Peer {
    let process = Running::start(Command::new(LAB).args(["extension", "--scripted"]).current_dir(stage.path()));
    let ready = stage.path().join("ready.json");
    until("公布连接参数", Duration::from_secs(10), || ready.exists()).await;
    let settings: Value = serde_json::from_slice(&fs::read(ready).unwrap()).unwrap();
    Peer { process, tls: dial(&settings).await.unwrap(), token: decode(&settings, "token") }
}

async fn admitted(stage: &Stage) -> Peer {
    let mut peer = connect(stage).await;
    peer.tls.write_all(&peer.token).await.unwrap();
    let mut answer = [0xff; 8];
    assert_eq!(soon(peer.tls.read(&mut answer)).await.unwrap(), 1);
    assert_eq!(answer[0], 0);
    peer
}

#[tokio::test]
async fn both_directions_are_relayed_until_the_test_finishes() {
    let stage = Stage::new();
    let Peer { mut process, mut tls, .. } = admitted(&stage).await;
    tls.write_all(b"{\"kind\":\"probe\"}\n").await.unwrap();
    assert_eq!(process.event().await, json!({"kind": "probe"}));
    process.input.as_mut().unwrap().write_all(b"\0\x01raw").await.unwrap();
    process.input = None;
    let mut answer = Vec::new();
    // 对端以 close_notify 正常结束，否则这里是错误。
    soon(tls.read_to_end(&mut answer)).await.unwrap();
    assert_eq!(answer, b"\0\x01raw");
    drop(tls);
    let (status, errors) = process.ended().await;
    assert!(status.success(), "{errors}");
}

#[tokio::test]
async fn an_extension_that_leaves_ends_the_peer() {
    let stage = Stage::new();
    let Peer { process, tls, .. } = admitted(&stage).await;
    drop(tls);
    let (status, errors) = process.ended().await;
    assert!(status.success(), "{errors}");
}

/// 应答说完之后扩展可以直接离开，途中复位则是中断。
#[tokio::test]
async fn only_a_reset_after_the_answers_is_a_normal_ending() {
    for answered in [true, false] {
        let stage = Stage::new();
        let Peer { mut process, mut tls, .. } = admitted(&stage).await;
        if answered {
            process.input = None;
            assert_eq!(soon(tls.read(&mut [0])).await.unwrap(), 0);
        }
        reset(tls.into_inner().0, false);
        let (status, errors) = process.ended().await;
        assert_eq!(status.success(), answered, "{errors}");
    }
}

#[tokio::test]
async fn requests_before_the_answer_and_wrong_tokens_are_failures() {
    for (tamper, extra) in [(0, &b"{}\n"[..]), (1, b"")] {
        let stage = Stage::new();
        let Peer { process, mut tls, mut token } = connect(&stage).await;
        token[0] ^= tamper;
        tls.write_all(&[&token, extra].concat()).await.unwrap();
        let (status, errors) = process.ended().await;
        assert!(!status.success() && errors.contains("令牌不符"), "{errors}");
    }
}
