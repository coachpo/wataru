//! 一条受监管的线路，以及承载它的组件。

use crate::{cloudflare, uu};
use serde::{Deserialize, Serialize};
use wataru_base::{Fault, Result, Target};
use wataru_config::{Plan, Route, RouteKind, Transport};

/// 组件程序和它的登录状态目录。随安装位置和本机登录变化，不属于可以搬运的业务配置。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Location {
    pub helper: String,
    pub state_dir: String,
}

/// 本机安装的组件。没有给出的组件，用到它的线路不能启动。
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Components {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uu: Option<Location>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cloudflare: Option<Location>,
}

/// 线路的标识和承载方式。两项都相同就是同一条线路，可以共用同一个组件。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Line {
    pub id: String,
    pub endpoint_id: String,
    pub carrier: Carrier,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Carrier {
    /// 直接拨号，没有组件。
    Tcp {
        host: String,
        port: u16,
    },
    Uu(uu::Config),
    Cloudflare(cloudflare::Access),
    /// 出口一侧的连接器，把 Cloudflare 收到的连接送到本机出口。
    Connector(cloudflare::Connector),
}

impl Line {
    /// 计划用到的全部线路，次序相同。
    pub fn all(plan: &Plan, components: &Components) -> Result<Vec<Self>> {
        // UU 组件分配本地端点时要避开入口的端口。
        let port = plan.configuration().inbound.listen_port;
        plan.routes().iter().map(|route| Self::new(route, components, port)).collect()
    }

    fn new(route: &Route, components: &Components, listen_port: u16) -> Result<Self> {
        let installed = |location: &Option<Location>, code| {
            let missing = || Fault::new(code, "缺少这条线路所需的内置组件，请重新安装应用。").with_route(&route.id);
            location.clone().ok_or_else(missing)
        };
        let carrier = match &route.transport {
            Transport::Tcp { dial_host, dial_port } => Carrier::Tcp { host: dial_host.clone(), port: *dial_port },
            Transport::Uu { uu } => {
                let Location { helper, state_dir } = installed(&components.uu, uu::HELPER)?;
                let target = Target::new(&uu.exit_host, uu.exit_port).to_string();
                Carrier::Uu(uu::Config { helper, state_dir, device_id: uu.device_id.clone(), target, listen_port })
            }
            Transport::Cloudflare { cloudflare } => {
                let Location { helper, state_dir } = installed(&components.cloudflare, cloudflare::HELPER)?;
                Carrier::Cloudflare(cloudflare::Access { helper, state_dir, hostname: cloudflare.hostname.clone() })
            }
        };
        Ok(Self { id: route.id.clone(), endpoint_id: route.endpoint_id.clone(), carrier })
    }

    pub fn kind(&self) -> RouteKind {
        match self.carrier {
            Carrier::Tcp { .. } => RouteKind::Tcp,
            Carrier::Uu(_) => RouteKind::Uu,
            Carrier::Cloudflare(_) | Carrier::Connector(_) => RouteKind::Cloudflare,
        }
    }

    /// 启动之前核对组件能否在本机运行，不联网，也不读取登录内容。
    pub async fn check(&self) -> Result<()> {
        let checked = match &self.carrier {
            Carrier::Tcp { .. } => Ok(()),
            Carrier::Uu(config) => uu::check(&config.helper, &config.state_dir).await,
            Carrier::Cloudflare(access) => cloudflare::check(access).await,
            Carrier::Connector(connector) => cloudflare::check_connector(connector).await,
        };
        checked.map_err(|fault| fault.with_route(&self.id))
    }
}
