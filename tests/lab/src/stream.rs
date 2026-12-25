//! 把一个数据报会话接到标准输入输出，由其他语言编写的测试逐帧提供和核对数据。

use bytes::BytesMut;
use serde_json::Value;
use std::{fs, time::Duration};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, stdin, stdout};
use twinferry_base::{Abort, Fault, Result, Target, config::Token};
use twinferry_lab::{HOST, datagram, fixture, soon};
use twinferry_tls::{ClientTls, Trust};
use twinferry_tunnel::{
    Tunnel,
    open::{Exit, Identity},
    packet::Request,
};

/// 双向搬运长度前缀的数据报。`input` 结束后由 `end` 决定如何结束会话，随后等待双方关闭。
pub async fn frames(
    tunnel: &Tunnel,
    mut input: impl AsyncRead + Unpin,
    mut output: impl AsyncWrite + Unpin,
    end: impl AsyncFnOnce(),
) -> Result<()> {
    let upload = async {
        let mut buffer = BytesMut::new();
        loop {
            buffer.reserve(64 * 1024);
            if input.read_buf(&mut buffer).await? == 0 {
                end().await;
                return Ok::<_, Fault>(());
            }
            tunnel.write(buffer.split().freeze()).await?;
        }
    };
    let download = async {
        let mut wanted = true;
        while let Some(chunk) = tunnel.read().await? {
            // 对端程序可能先退出，剩余的回包不再需要。
            wanted = wanted && output.write_all(&chunk).await.is_ok() && output.flush().await.is_ok();
        }
        let _ = output.shutdown().await;
        Ok(())
    };
    tokio::try_join!(upload, download)?;
    tunnel.closed().await
}

/// `request` 形如 `{"kind":"udp","target":{"host":…,"port":…}}` 或 `{"kind":"ip","mtu":1280}`。
/// 带 `cancel` 时建立会话后立即取消：`destroy` 直接放弃会话，`abort` 经取消信号。
pub async fn run(port: &str, ca_file: &str, token_file: &str, request: &str) {
    let specification: Value = serde_json::from_str(request).expect("请求是 JSON");
    let token = fs::read_to_string(token_file).expect("凭据文件");
    let identity = Identity {
        name: fixture::NAME.into(),
        tls: ClientTls::new(&Trust::from_pem(&fs::read(ca_file).expect("CA 文件"))),
        token: Token::parse(token.trim()).expect("凭据格式"),
    };
    let heartbeat = Duration::from_secs(6);
    let exit = Exit { identity, heartbeat, ..datagram::exit(HOST, port.parse().expect("端口")) };
    let capabilities = datagram::probe(&exit).await.expect("能力探测");
    let request = match specification["kind"].as_str() {
        Some("udp") => {
            assert!(capabilities.udp, "出口没有启用 UDP");
            let target = &specification["target"];
            let port = target["port"].as_u64().and_then(|port| u16::try_from(port).ok());
            Request::Udp(Target::new(target["host"].as_str().expect("目标主机"), port.expect("目标端口")))
        }
        Some("ip") => {
            assert!(capabilities.ip, "出口没有启用 IP");
            let mtu = specification["mtu"].as_u64().and_then(|mtu| u16::try_from(mtu).ok());
            Request::Ip { mtu: mtu.expect("MTU") }
        }
        _ => panic!("请求类型只能是 udp 或 ip"),
    };
    let signal = Abort::new();
    let (tunnel, grant) = datagram::open(&exit, &request, &signal).await.expect("建立会话");
    if let Request::Ip { mtu } = request {
        assert_eq!(grant.mtu, mtu);
    }
    match specification["cancel"].as_str() {
        None => {
            let carried = frames(&tunnel, stdin(), stdout(), async || tunnel.finish()).await;
            carried.expect("数据报会话中断");
        }
        Some("abort") => {
            signal.abort(Fault::aborted("测试取消"));
            let cancelled = signal.run(tunnel.failed()).await;
            assert!(cancelled.is_err(), "取消信号没有生效");
            let observer = tunnel.observer();
            drop(tunnel);
            soon(observer.closed()).await;
        }
        Some("destroy") => {
            tunnel.destroy(Fault::aborted("测试取消"));
            assert!(soon(tunnel.closed()).await.is_err());
        }
        Some(other) => panic!("未知的取消方式 {other}"),
    }
}
