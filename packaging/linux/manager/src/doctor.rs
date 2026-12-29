//! 诊断：配置检查、出口的本机认证探测，以及 IP 出口所需的系统状态。都不修改网络。

use crate::{
    check::check,
    command::spawn_failed,
    control::{Action, manage},
    package::{Package, Role},
    settings::{Identity, Settings},
};
use serde::Serialize;
use serde_json::{Map, Value, json};
use std::{fs, path::Path, process::Stdio, time::Duration};
use tokio::process::Command;
use wataru_base::{
    Abort, Fault, Result, Target,
    config::{Env, HEARTBEAT, load_token},
    listener::{address_text, local_host},
    resolve::Resolver,
};
use wataru_tunnel::{
    open::{self, Exit, open_packet},
    packet::{Capabilities, Request},
};

const PROBE_LIMIT: Duration = Duration::from_secs(5);
const TUN_DEVICE: &str = "/dev/net/tun";
const TUN_MTU: &str = "/sys/class/net/wataru0/mtu";

/// 检查全部已启用的组件，返回输出内容和是否一切正常。单项失败不影响其他项。
///
/// 没有启动服务不算故障。
pub async fn doctor(package: &Package) -> Result<(Value, bool)> {
    let settings = Settings::load(package)?;
    let status = manage(package, Action::Status, None).await?;
    let mut healthy = true;
    let mut checks = Map::new();
    for role in Role::ALL.into_iter().filter(|role| settings.enabled(*role)) {
        let component = &status["components"][role.name()];
        let result = examine(package, &settings, role, &component["listening"]).await;
        let broken = !status["manager"].is_null() && matches!(component["state"].as_str(), Some("failed" | "backoff"));
        healthy &= result.is_ok() && !broken;
        let result = result.unwrap_or_else(|fault| json!({ "error": fault.message }));
        checks.insert(role.name().to_owned(), result);
    }
    if settings.is_on("tun") {
        let ip = ip_status(package, &settings).await;
        healthy &= ip.helper_ready == Some(true);
        checks.insert("ip".to_owned(), json!(ip));
    }
    let mut output =
        Map::from_iter([("configFile".to_owned(), json!(package.config_file())), ("checks".to_owned(), checks.into())]);
    if let Value::Object(status) = status {
        output.extend(status);
    }
    Ok((output.into(), healthy))
}

async fn examine(package: &Package, settings: &Settings, role: Role, listening: &Value) -> Result<Value> {
    let mut report = check(package, settings, role).await?;
    if role == Role::Server && !listening.is_null() {
        report["authenticated"] = json!(probe(settings, listening).await?);
    }
    Ok(report)
}

/// 出口承认的能力。
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Authenticated {
    capabilities: Capabilities,
    /// 未启用 IP 时为 0。
    mtu: u16,
    peer_address: String,
}

/// 以客户端的身份完成 TLS、认证和能力协商，不访问任何业务目标。
async fn probe(settings: &Settings, listening: &Value) -> Result<Authenticated> {
    let Identity { token, ca, .. } = settings.identity();
    let token = load_token(Some(&token.to_string_lossy()), &Env::default())?;
    let ca = ca.exists().then(|| ca.to_string_lossy());
    let host = local_host(listening["host"].as_str().unwrap_or_default());
    let port = listening["port"].as_u64().and_then(|port| port.try_into().ok()).unwrap_or_default();
    let exit = Exit {
        server: Target::new(host, port),
        resolver: Resolver::new(Duration::ZERO),
        identity: open::Identity::load(settings.text("name"), ca.as_deref(), token)?,
        avoid: None,
        connect: PROBE_LIMIT,
        heartbeat: HEARTBEAT,
        stall: wataru_base::config::STALL,
    };
    let (tunnel, grant) = open_packet(&exit, &Request::Probe, &Abort::new(), &|_| {}).await?;
    Ok(Authenticated { capabilities: grant.capabilities, mtu: grant.mtu, peer_address: address_text(&tunnel.peer()) })
}

/// IP 出口的准备情况。`helper_ready` 只说明权限和设备具备，不代表接口空闲或已配置回程。
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct IpStatus {
    configured: Value,
    #[serde(rename = "maxMTU")]
    max_mtu: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    helper_ready: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    helper_error: Option<String>,
    tun_device: bool,
    /// 当前会话的接口 MTU，没有会话时为空。
    #[serde(rename = "activeMTU")]
    active_mtu: Option<u32>,
    forward4: bool,
    forward6: bool,
}

pub async fn ip_status(package: &Package, settings: &Settings) -> IpStatus {
    // 内核没有对应协议族时文件不存在，同样是没有转发。
    let forwards =
        |file: &str| fs::read_to_string(Path::new("/proc/sys/net").join(file)).is_ok_and(|value| value.trim() == "1");
    let helper = if settings.is_on("tun") { Some(check_helper(package).await) } else { None };
    IpStatus {
        configured: settings.value("tun").clone(),
        max_mtu: settings.value("mtu").clone(),
        helper_ready: helper.as_ref().map(Result::is_ok),
        helper_error: helper
            .and_then(Result::err)
            .map(|fault| fault.message.to_string())
            .filter(|text| !text.is_empty()),
        tun_device: Path::new(TUN_DEVICE).exists(),
        active_mtu: fs::read_to_string(TUN_MTU).ok().and_then(|mtu| mtu.trim().parse().ok()),
        forward4: forwards("ipv4/ip_forward"),
        forward6: forwards("ipv6/conf/all/forwarding"),
    }
}

/// 由组件自己核对权限、设备和转发，失败时附它给出的原因。
async fn check_helper(package: &Package) -> Result<()> {
    let mut command = Command::new(package.bin("wataru-tun"));
    command.arg("--check").env_clear().stdin(Stdio::null());
    let output = command.output().await.map_err(spawn_failed(&command))?;
    if output.status.success() {
        return Ok(());
    }
    Err(Fault::plain(String::from_utf8_lossy(&output.stderr).trim().to_owned()))
}
