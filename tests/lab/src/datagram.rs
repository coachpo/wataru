//! 直接使用隧道协议库的客户端，承载数据报或 IP 帧。

use crate::{fixture, pattern, soon};
use std::time::Duration;
use wataru_base::{Abort, Result, Target, resolve::Resolver};
use wataru_tunnel::{
    Tunnel,
    open::{Exit, open_packet, open_tcp},
    packet::{Capabilities, Grant, Request},
    proto::Exact,
};

/// 建立一个数据报会话，并像产品的调用方一样启动双向存活检测。
pub async fn open(exit: &Exit, request: &Request, signal: &Abort) -> Result<(Tunnel, Grant)> {
    let (tunnel, grant) = open_packet(exit, request, signal, &|_| {}).await?;
    tunnel.monitor();
    Ok((tunnel, grant))
}

/// 使用夹具身份连接 `host:port` 的出口。
pub fn exit(host: &str, port: u16) -> Exit {
    Exit {
        server: Target::new(host, port),
        resolver: Resolver::new(Duration::ZERO),
        identity: fixture::identity(fixture::TOKEN),
        avoid: None,
        connect: Duration::from_secs(20),
        heartbeat: Duration::from_secs(90),
    }
}

pub async fn probe(exit: &Exit) -> Result<Capabilities> {
    let opened = open_packet(exit, &Request::Probe, &Abort::new(), &|_| {}).await;
    opened.map(|(_, grant)| grant.capabilities)
}

pub async fn tcp(exit: &Exit, target: Target) -> Result<Tunnel> {
    open_tcp(exit, &target, &Abort::new(), &|_| {}).await
}

/// 一个 UDP 会话。
pub struct Session {
    pub tunnel: Tunnel,
}

impl Session {
    pub async fn udp(exit: &Exit, target: Target) -> Result<Self> {
        let (tunnel, _) = open(exit, &Request::Udp(target), &Abort::new()).await?;
        Ok(Self { tunnel })
    }

    /// 发出一个以 `number` 开头的数据报，返回它的线上字节。
    pub async fn send(&self, number: u32, size: u16) -> Vec<u8> {
        let mut packet = pattern(size.into(), number.into());
        packet[..4].copy_from_slice(&number.to_be_bytes());
        let frame = [&size.to_be_bytes()[..], &packet].concat();
        self.tunnel.write(frame.clone()).await.expect("数据报会话可写");
        frame
    }

    /// 下一个回包必须与 `frame` 完全相同。
    pub async fn receive(&self, frame: &[u8]) {
        let back = soon(self.tunnel.read_exact(frame.len())).await.expect("数据报会话可读");
        assert!(back == frame, "回传数据报与第 {:?} 个不符", &frame[2..6]);
    }

    /// 正常结束会话并等待双方关闭。
    pub async fn finish(self) {
        self.tunnel.finish();
        assert_eq!(soon(self.tunnel.read()).await, Ok(None));
        assert_eq!(soon(self.tunnel.closed()).await, Ok(()));
    }
}
