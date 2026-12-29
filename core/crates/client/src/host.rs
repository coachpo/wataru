//! 入口需要宿主配合的事。

use std::{
    future::ready,
    net::{IpAddr, SocketAddr},
    pin::Pin,
};
use wataru_base::Result;
use wataru_routing::LineID;
use wataru_tunnel::{Tunnel, link::Observer};

/// 宿主提供的能力和要接收的通知。
///
/// 默认实现适用于没有系统扩展、也不管理外部传输组件的宿主。通知在内核的任务里同步执行，不能阻塞。
pub trait Host: Send + Sync + 'static {
    /// 系统当前使用的 DNS 服务器。独立 DNS 代理与远端 IP 隧道同时启用时，它们必须留在隧道之外，漏掉一个就
    /// 可能让查询回到隧道形成循环。换网后列表会变，每次使用都重新询问。
    fn system_resolvers(&self) -> Vec<IpAddr> {
        Vec::new()
    }

    /// 为这次会话装载系统路由之前，重新采集传输组件此刻的外层地址，并经 [`Engine::update`](crate::Engine::update)
    /// 交回之后才完成。会话已经不可交接时，采到的地址不能再交回：它会盖掉之后更新的状态。
    fn refresh_outside(&self, _session: IpSession) -> Pin<Box<dyn Future<Output = Result<()>> + Send + '_>> {
        Box::pin(ready(Ok(())))
    }

    /// 经这条线路的本地端口真实建链成功。
    fn connected(&self, _route_id: &str, _dial_port: u16) {}

    /// 不再有快照或连接使用这条线路，可以停止它的传输组件。
    fn released(&self, _line: &LineID) {}
}

/// 不管理任何外部组件的宿主。
pub struct Standalone;

impl Host for Standalone {}

/// 等待装载系统路由的一次远端 IP 会话。
#[derive(Clone)]
pub struct IpSession {
    peer: SocketAddr,
    tunnel: Observer,
}

impl IpSession {
    /// 本次会话实际连接的地址。
    pub fn peer(&self) -> SocketAddr {
        self.peer
    }

    /// 会话仍可交接。出口开始排空或会话中断之后就不再是，不必等到连接释放。
    pub fn is_active(&self) -> bool {
        self.tunnel.packet_active()
    }
}

impl From<&Tunnel> for IpSession {
    fn from(tunnel: &Tunnel) -> Self {
        Self { peer: tunnel.peer(), tunnel: tunnel.observer() }
    }
}
