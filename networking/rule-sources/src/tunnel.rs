//! 经指定的本机代理入口建立连接。

use bytes::BytesMut;
use socket2::SockRef;
use std::{net::Ipv4Addr, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
};
use wataru_base::{Fault, Result, Target, clock::Tick, fault::RESET, sock::tune};
use wataru_http1::HeadReader;

const MAX_HEAD: usize = 16 * 1024;

pub enum Open {
    Connected(TcpStream),
    /// 并非 200，或应答后还有多余字节：尚未发出 TLS 握手，那些字节不可能来自目标。
    Refused,
    TimedOut,
}

/// 请本机 `port` 上的代理接通 `target`。本机拨号和代理建链共用外层下载期限。
pub async fn connect(port: u16, target: &Target, deadline: Tick) -> Result<Open> {
    if Tick::now() >= deadline {
        return Ok(Open::TimedOut);
    }
    let proxy = (Ipv4Addr::LOCALHOST, port);
    let mut stream = TcpStream::connect(proxy)
        .await
        .map_err(|error| Fault::syscall("connect", &error, format_args!("{}:{port}", proxy.0)))?;
    tune(&stream);
    if Tick::now() >= deadline {
        return Ok(Open::TimedOut);
    }
    // 入口把 FIN 当作合法半关闭。等待 CONNECT 应答时超时或取消，必须用 RST 撤销建链。
    SockRef::from(&stream).set_linger(Some(Duration::ZERO))?;
    let accepted = negotiate(&mut stream, target).await;
    SockRef::from(&stream).set_linger(None)?;
    Ok(if accepted? { Open::Connected(stream) } else { Open::Refused })
}

async fn negotiate(stream: &mut TcpStream, target: &Target) -> Result<bool> {
    let request = format!("CONNECT {target} HTTP/1.1\r\nHost: {target}\r\nConnection: close\r\n\r\n");
    stream.write_all(request.as_bytes()).await?;
    let mut reader = HeadReader::new(Some(MAX_HEAD));
    // 容量决定一次能取走多少。和应答一起到达的多余字节必须同时读出，才能发现。
    let mut input = BytesMut::with_capacity(MAX_HEAD);
    let head = loop {
        if stream.read_buf(&mut input).await? == 0 {
            return Err(Fault::new(RESET, "代理在应答完成前关闭了连接"));
        }
        if let Some(head) = reader.response(&mut input, "CONNECT")? {
            break head;
        }
    };
    Ok(head.status == 200 && input.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_completed_connect_preserves_normal_close_and_half_close() {
        let target = Target::new("feed.example", 443);
        for status in ["200 OK", "403 Forbidden"] {
            let (port, incoming) = crate::testing::pending_connect("feed.example:443").await;
            let reply = async {
                let mut proxy = incoming.await;
                proxy.write_all(format!("HTTP/1.1 {status}\r\n\r\n").as_bytes()).await.unwrap();
                proxy.shutdown().await.unwrap();
                proxy
            };
            let deadline = Tick::now() + Duration::from_secs(20);
            let (result, mut proxy) = tokio::join!(connect(port, &target, deadline), reply);
            if status == "200 OK" {
                let Open::Connected(mut stream) = result.unwrap() else { panic!("代理未接通") };
                assert_eq!(stream.read(&mut [0]).await.unwrap(), 0);
                stream.write_all(b"x").await.unwrap();
                assert_eq!(proxy.read_u8().await.unwrap(), b'x');
            } else {
                assert!(matches!(result.unwrap(), Open::Refused));
            }
            assert_eq!(proxy.read(&mut [0]).await.unwrap(), 0);
        }
    }
}
