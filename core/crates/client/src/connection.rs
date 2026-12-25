//! 一条本地应用连接。

use crate::{
    checks::Check,
    metrics::{Flow, Protocol},
    open::{Entry, Origin},
};
use std::sync::Arc;
use twinferry_base::{Fault, Target, log::log, sock};
use twinferry_tunnel::{
    Channel, Tcp,
    relay::{Stall, relay},
};

pub struct Local {
    pub tcp: Tcp,
    /// 应用的地址，只用于日志。
    pub peer: String,
    pub check: Option<Arc<Check>>,
}

impl Local {
    pub fn origin(&self, protocol: Protocol) -> Origin<'_> {
        Origin { peer: &self.peer, check: self.check.as_ref(), protocol }
    }

    /// 应用已复位连接。只结束写侧不算离开，它仍可能在等待响应。
    pub async fn gone(&self) -> Fault {
        sock::failed(self.tcp.stream()).await
    }

    /// 转发到两端都关闭，中断时记录原因。
    pub async fn relay(self, entry: &Entry, channel: Channel, flow: &Flow, protocol: Protocol, target: &Target) {
        let stall = Stall { limit: entry.common.stall, tunnels: false };
        if let Err(fault) = relay(channel, Channel::Tcp(self.tcp), stall).await {
            flow.interrupted(&fault);
            log(format_args!("中断 [{}] {} → {target}: {fault}", protocol.label(), self.peer));
        }
    }
}
