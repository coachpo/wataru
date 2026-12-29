//! 预览与校验：各处理标准输入里的一个请求。不创建接口、不查询进程、不解析域名，也不拨号。

use super::{
    Clock, Decide, Evidence, Family, Owner, Refusal, Subject,
    config::Config,
    router::{Grounds, Router, Verdict},
};
use futures::{
    FutureExt,
    future::{LocalBoxFuture, ready},
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    io::{self, Write},
    net::IpAddr,
    process::exit,
    rc::Rc,
};

const INVALID: Refusal = Refusal("invalid");

/// 只有配置决定请求能否处理；其余字段无效时，按无效的目标拒绝。
#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct Request {
    config: Config,
    host: Value,
    port: Value,
    src_port: Value,
    process: Value,
    bundle: Value,
}

/// 用户在预览里填写的应用。
struct Stated(Rc<Owner>);

impl Evidence for Stated {
    fn owner(&self) -> LocalBoxFuture<'_, Rc<Owner>> {
        ready(self.0.clone()).boxed_local()
    }

    fn resolve<'a>(&'a self, _: &'a str, _: Family) -> LocalBoxFuture<'a, Decide<IpAddr>> {
        ready(Err(Refusal("resolution_required"))).boxed_local()
    }
}

/// 角色 `local-tun --preview` 与 `local-tun --validate`。
pub fn main(validating: bool) -> ! {
    let mut line = String::new();
    let is_empty = matches!(io::stdin().read_line(&mut line), Ok(0));
    if is_empty {
        exit(0);
    }
    let (output, code) = match evaluate(&line, validating) {
        Ok(output) => (output, 0),
        Err(_) if validating => (json!({ "ready": false }), 1),
        Err(Refusal(reason)) => (json!({ "action": "reject", "reason": reason }), 1),
    };
    let _ = writeln!(io::stdout(), "{output}");
    exit(code);
}

/// 处理一个请求。只在请求或配置无效时失败；目标被拒绝也是预览的结果。
pub fn evaluate(line: &str, validating: bool) -> Decide<Value> {
    let request: Request = serde_json::from_str(line).map_err(|_| INVALID)?;
    let unused = Rc::new(|_, _, _| ready(None).boxed_local());
    let router = Router::new(&request.config, &Clock::system(), unused).map_err(|_| INVALID)?;
    if validating {
        return Ok(json!({ "action": "valid" }));
    }
    let mut grounds = Grounds::default();
    let action = futures::executor::block_on(plan(&router, &request, &mut grounds));
    let action = action.unwrap_or_else(|Refusal(reason)| {
        grounds.reason = Some(reason);
        "reject"
    });
    Ok(json!(Verdict { action, grounds }))
}

async fn plan(router: &Router, request: &Request, grounds: &mut Grounds) -> Decide<&'static str> {
    let port = |value: &Value| value.as_u64().and_then(|port| u16::try_from(port).ok()).filter(|port| *port > 0);
    let text = |value: &Value| value.as_str().map(str::to_owned);
    let destination_port = port(&request.port).ok_or(INVALID)?;
    let target = router.names.preview(request.host.as_str().ok_or(INVALID)?)?;
    let owner = Owner { process: text(&request.process), bundle: text(&request.bundle), ..Owner::default() };
    let stated = Stated(Rc::new(owner));
    let mut subject = Subject::new(&target.host, target.address, target.family, destination_port, &stated);
    subject.source_port = port(&request.src_port);
    subject.preview = true;
    let destination = router.choose(&router.rules.current(), &subject, grounds).await?;
    Ok(match &*destination {
        "reject" => "reject",
        "direct" => {
            grounds.entry_id = Some(destination);
            "direct"
        }
        _ => {
            grounds.entry_id = Some(router.candidates(&destination, None)?.swap_remove(0));
            "proxy"
        }
    })
}
