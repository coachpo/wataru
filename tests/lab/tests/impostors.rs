//! 有缺陷的本机桥必须真的认得出扩展的错误，否则 Swift 一侧的反例测试没有意义。

mod support;

use serde_json::Value;
use std::{fs, time::Duration};
use support::{LAB, Running, Stage, decode, dial};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
    process::Command,
};
use tokio_rustls::client::TlsStream;
use twinferry_lab::{soon, until};

const MODES: [&str; 5] = ["wrongCertificate", "missingALPN", "badAck", "eofAck", "joinedAck"];

/// 这里只检查有缺陷的对端，内核由固定应答代替。
const KERNEL: &str = r#"#!/bin/sh
while read -r request; do
  id=${request#*'"requestID":"'} data='{"state":"absent"}'
  case $request in
    *'"action":"start"'*) : > "$3/live" ;;
    *'"action":"stop"'*) rm "$3/live" ;;
  esac
  if [ -e "$3/live" ]; then
    data='{"state":"listening","bridge":{},"metrics":{"activeCount":0,"directUpBytes":1,"directDownBytes":1}}'
  fi
  printf '{"requestID":"%s","outcome":"succeeded","data":%s}\n' "${id%%\"*}" "$data"
done
"#;

struct Fixture {
    stage: Stage,
    process: Running,
    impostors: Value,
}

impl Fixture {
    async fn start() -> Self {
        let stage = Stage::new();
        let kernel = stage.program("kernel", KERNEL);
        let directory = stage.path().join("test");
        fs::create_dir(&directory).unwrap();
        let mut command = Command::new(LAB);
        command.arg("extension").current_dir(&directory).env("TWINFERRY_CORE", kernel).env("TMPDIR", &directory);
        let process = Running::start(&mut command);
        let ready = directory.join("ready.json");
        until("公布连接参数", Duration::from_secs(10), || ready.exists()).await;
        let mut ready: Value = serde_json::from_slice(&fs::read(ready).unwrap()).unwrap();
        Self { stage, process, impostors: ready["impostors"].take() }
    }

    /// 走到扩展应当停下的地方。证书不对时没有连接可用。
    async fn visit(&self, mode: &str) -> Option<TlsStream<TcpStream>> {
        let settings = &self.impostors[mode];
        let mut tls = match dial(settings).await {
            Ok(tls) => tls,
            Err(error) => {
                assert_eq!(mode, "wrongCertificate", "{error}");
                return None;
            }
        };
        assert_eq!(tls.get_ref().1.alpn_protocol().is_none(), mode == "missingALPN");
        if mode != "missingALPN" {
            tls.write_all(&decode(settings, "token")).await.unwrap();
            let mut answer = [0; 64];
            let count = soon(tls.read(&mut answer)).await.unwrap();
            assert_ne!(answer[..count], [0], "{mode} 的应答与真实的一侧相同");
        }
        Some(tls)
    }

    /// 测试结束，返回夹具是否认为扩展没有出错，以及它给出的原因。
    async fn finish(mut self) -> (bool, String) {
        self.process.input = None;
        let (status, errors) = self.process.ended().await;
        // 两个实例都已停止，状态目录随之删除。
        let left: Vec<_> = fs::read_dir(self.stage.path().join("test")).unwrap().collect();
        assert_eq!(left.len(), 1, "{left:?}");
        (status.success(), errors)
    }
}

#[tokio::test]
async fn an_extension_that_stops_in_time_passes() {
    let fixture = Fixture::start().await;
    for mode in MODES {
        fixture.visit(mode).await;
    }
    let (passed, errors) = fixture.finish().await;
    assert!(passed, "{errors}");
}

#[tokio::test]
async fn every_impostor_must_be_visited() {
    for skipped in MODES {
        let fixture = Fixture::start().await;
        for mode in MODES.into_iter().filter(|mode| *mode != skipped) {
            fixture.visit(mode).await;
        }
        let (passed, errors) = fixture.finish().await;
        assert!(!passed && errors.contains(&format!("{skipped} 未连接")), "{errors}");
    }
}

#[tokio::test]
async fn saying_more_or_staying_connected_is_a_failure() {
    for (faulty, secret, reason) in [
        ("missingALPN", true, "missingALPN 收到了令牌或扩展请求"),
        ("badAck", true, "badAck 收到了扩展请求"),
        ("eofAck", true, "eofAck 收到了扩展请求"),
        ("joinedAck", true, "joinedAck 收到了扩展请求"),
        ("badAck", false, "badAck 的连接收尾"),
    ] {
        let fixture = Fixture::start().await;
        let mut held = None;
        for mode in MODES {
            let tls = fixture.visit(mode).await;
            if mode == faulty {
                held = tls;
            }
        }
        if secret {
            let mut tls = held.take().unwrap();
            tls.write_all(b"{\"kind\":\"tcp\",\"domain\":\"not-sent.test\"}\n").await.unwrap();
            // 夹具发现错误后可能先断开。
            let _ = tls.shutdown().await;
        }
        let (passed, errors) = fixture.finish().await;
        assert!(!passed && errors.contains(reason), "{errors}");
    }
}
