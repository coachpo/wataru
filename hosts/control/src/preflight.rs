//! 启动和切换前的完整校验。每个问题都指出对应的设置项，控制台据此定位。
//!
//! 只核对会用到的出口和线路：闲置的没有填完，或者凭据已经失效，都不妨碍使用其他出口。

use serde::Deserialize;
use std::path::Path;
use wataru_base::{
    Fault, Result,
    config::{Token, read_file},
};
use wataru_config::{Endpoint, Plan};
use wataru_policy::database::read_database;
use wataru_supervisor::Setup;
use wataru_tls::{check_identity, check_pem};
use wataru_transports::Line;

pub fn field(name: &'static str, message: impl Into<wataru_base::fault::Text>) -> Fault {
    Fault::new("ERR_CONFIG", message).with_field(name)
}

/// 出口身份所需的文件与名称。
#[derive(Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Identity {
    #[serde(default)]
    server_name: String,
    #[serde(default)]
    token_file: String,
    ca_file: Option<String>,
}

impl From<&Endpoint> for Identity {
    fn from(endpoint: &Endpoint) -> Self {
        let Endpoint { server_name, token_file, ca_file, .. } = endpoint.clone();
        Self { server_name, token_file, ca_file }
    }
}

impl Identity {
    pub fn check(&self) -> Result<()> {
        Token::load(&self.token_file).map_err(|_| field("tokenFile", "客户端凭据不可读或格式不正确，请重新选择。"))?;
        check_identity(&self.server_name).map_err(|fault| field("serverName", fault.to_string()))?;
        if let Some(path) = self.ca_file.as_deref().filter(|path| !path.is_empty()) {
            let checked = read_file(path).and_then(|pem| check_pem(&pem));
            checked.map_err(|_| field("caFile", "无法读取信任证书，请检查 PEM 文件。"))?;
        }
        Ok(())
    }
}

/// 返回由配置得出的计划，也就是内核实际会用到的出口和线路。
pub async fn preflight(setup: &Setup, rules_file: &Path) -> Result<Plan> {
    let plan = Plan::new(setup.configuration.clone())?;
    let policy = plan.compile(&read_database(Some(rules_file))?)?;
    plan.check_tunnel(&policy)?;
    for endpoint in plan.endpoints() {
        let route = plan.routes().iter().find(|route| route.endpoint_id == endpoint.id).expect("有线路用到它");
        Identity::from(endpoint).check().map_err(|fault| fault.with_route(&route.id))?;
    }
    if plan.needs_routes() {
        for line in Line::all(&plan, &setup.components)? {
            line.check().await?;
        }
    }
    Ok(plan)
}
