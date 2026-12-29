//! 一条本地应用连接。

use crate::{
    checks::Check,
    metrics::{Flow, Protocol},
    open::{Applicant, Entry, Origin},
};
use std::{net::SocketAddr, sync::Arc};
use wataru_base::{Fault, Target, log::log, sock};
use wataru_tunnel::{
    Channel, Tcp,
    relay::{Stall, relay},
};

/// 应用连接的两端：（应用，入口）。
pub type Ends = (SocketAddr, SocketAddr);

pub struct Local {
    pub tcp: Tcp,
    /// 应用的地址，只用于日志。
    pub peer: String,
    pub check: Option<Arc<Check>>,
}

impl Applicant for Tcp {
    fn connected(&self) -> bool {
        sock::check_connected(self.stream()).is_ok()
    }
}

impl Local {
    pub fn origin(&self, protocol: Protocol) -> Origin<'_> {
        Origin { peer: &self.peer, ends: ends(&self.tcp), check: self.check.as_ref(), protocol, applicant: &self.tcp }
    }

    /// 应用已复位连接。只结束写侧不算离开，它仍可能在等待响应。
    pub async fn gone(&self) -> Fault {
        sock::failed(self.tcp.stream()).await
    }

    /// 转发到两端都关闭，中断时记录原因。
    pub async fn relay(self, entry: &Entry, channel: Channel, flow: &Flow, protocol: Protocol, target: &Target) {
        let stall = Stall { limit: entry.limits().stall, tunnels: false };
        if let Err(fault) = relay(channel, Channel::Tcp(self.tcp), stall, flow.signal()).await {
            flow.interrupted(&fault);
            log(format_args!("中断 [{}] {} → {target}: {fault}", protocol.label(), self.peer));
        }
    }
}

/// 从套接字读出 [`Ends`]，应用已经离开时可能读不到。
pub fn ends(tcp: &Tcp) -> Option<Ends> {
    let stream = tcp.stream();
    stream.peer_addr().ok().zip(stream.local_addr().ok())
}
