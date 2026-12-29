//! 一次桌面启动要运行什么。

use crate::Role;
use serde::{Deserialize, Serialize};
use wataru_base::Result;
use wataru_config::{Configuration, Plan};
use wataru_transports::{Components, cloudflare::Connector};

/// 监管进程看管的内容。
#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Work {
    /// 本地入口和它的线路组件。
    Client(Box<Setup>),
    Server(Exit),
}

/// 入口的业务配置，以及这台机器上的环境。
#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Setup {
    pub configuration: Configuration,
    #[serde(default)]
    pub components: Components,
    /// 当前网络的标识。
    #[serde(rename = "networkID", default, skip_serializing_if = "Option::is_none")]
    pub network_id: Option<String>,
}

/// 出口的命令行，以及可选的 Cloudflare 连接器。参数里只有文件路径，没有凭据内容。
#[derive(Clone, Serialize, Deserialize)]
pub struct Exit {
    pub args: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub connector: Option<Connector>,
}

impl Work {
    pub fn role(&self) -> Role {
        match self {
            Self::Client(_) => Role::Client,
            Self::Server(_) => Role::Server,
        }
    }

    /// 实例报告的线路标识，启动方必须给出同样的值。
    pub fn route_id(&self) -> Result<String> {
        match self {
            Self::Client(setup) => Ok(Plan::new(setup.configuration.clone())?.route_id().to_owned()),
            Self::Server(_) => Ok(String::new()),
        }
    }
}
