//! 一条业务交给谁处理。建链和预览共用这里的判定。

use serde::Serialize;
use wataru_base::Result;
use wataru_config::{Plan, Wanted, category};
use wataru_policy::{Action, Decision, Policy, Request};

/// 为什么建链。决定是否应用分流规则。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Purpose {
    Business,
    /// 固定 TCP 映射：总是经过出口。
    Fixed,
    /// 没有启用分流的入口：全部目标都按默认出口处理，包括回环和内网。
    Unfiltered,
    /// 出口链路检查：总是经过所选线路，不更换业务正在使用的线路。
    Check,
}

/// 一个目标会怎样处理。
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Preview {
    /// 经过代理时已补上实际使用的出口。
    #[serde(flatten)]
    pub decision: Decision,
    /// 可以使用的线路，次序与 [`Plan::routes`] 相同。实际选用哪一条还取决于它们当时的状态。直连和拒绝时为空。
    #[serde(rename = "routeIDs")]
    pub route_ids: Vec<String>,
}

/// 判定一个目标的去向。`policy` 须由 [`Plan::compile`] 得出。
pub(crate) fn decide(plan: &Plan, policy: &Policy, purpose: Purpose, request: &Request<'_>) -> Result<Decision> {
    Ok(match purpose {
        Purpose::Business => policy.decide(request)?,
        Purpose::Fixed => Decision::new(Action::Proxy, "固定 TCP · 出口目标"),
        Purpose::Unfiltered if plan.is_direct() => Decision::new(Action::Direct, "默认出口 · 本机直连"),
        Purpose::Unfiltered => Decision::new(Action::Proxy, "没有启用分流"),
        Purpose::Check => match plan.remote().filter(|_| !plan.is_direct()) {
            Some(remote) => {
                let route_id = Some(remote.route_id.clone());
                Decision { route_id, ..Decision::new(Action::Proxy, "出口链路检查") }
            }
            None => Decision::new(Action::Direct, "本机直连检查"),
        },
    })
}

/// 预览一个目标的去向，不访问网络。结论与实际建链一致，规则无法满足时报告同样的错误。
///
/// `network` 是当前网络的标识，它可能改变默认出口的线路策略。
pub fn preview(
    plan: &Plan,
    policy: &Policy,
    purpose: Purpose,
    request: &Request<'_>,
    network: &str,
) -> Result<Preview> {
    let mut decision = decide(plan, policy, purpose, request)?;
    if matches!(decision.action, Action::Direct | Action::Reject) {
        return Ok(Preview { decision, route_ids: Vec::new() });
    }
    let wanted = Wanted { endpoint_id: decision.endpoint_id.as_deref(), route_id: decision.route_id.as_deref() };
    let lines = plan.eligible(wanted, category(network))?;
    let routes = plan.routes();
    decision.endpoint_id = Some(routes[lines[0]].endpoint_id.clone());
    Ok(Preview { decision, route_ids: lines.into_iter().map(|line| routes[line].id.clone()).collect() })
}
