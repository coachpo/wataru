//! SOCKS5（RFC 1928）。只支持无认证的 CONNECT。

use crate::{
    connection::Local,
    metrics::{Protocol, reject},
    open::{Entry, Opened, open},
};
use twinferry_base::{Fault, Target, config::HANDSHAKE, fault::TIMED_OUT, log::log};
use twinferry_tunnel::proto::{Exact, Patient, read_host, read_port, status};

pub const VERSION: u8 = 5;
const NO_AUTH: u8 = 0;
const CONNECT: u8 = 1;
const NO_METHOD: [u8; 2] = [VERSION, 0xff];

/// 不做绑定，BND.ADDR 与 BND.PORT 一律为 0.0.0.0:0。
const fn reply(code: u8) -> [u8; 10] {
    [VERSION, code, 0, 1, 0, 0, 0, 0, 0, 0]
}

enum Refusal {
    /// 没有可接受的认证方式。
    Method,
    Command(u8),
    /// 请求无法解析，附应答状态。
    Malformed(u8, Fault),
}

impl From<Fault> for Refusal {
    fn from(fault: Fault) -> Self {
        Self::Malformed(status::GENERAL_FAILURE, fault)
    }
}

pub async fn serve(entry: &Entry, local: Local) {
    let target = match negotiate(&local).await {
        Ok(target) => target,
        Err(refusal) => return refuse(entry, local, refusal).await,
    };
    let origin = local.origin(Protocol::Socks5);
    let opened = open(entry, origin, &target.clone().into(), local.gone()).await;
    let Opened { channel, flow } = match opened {
        Ok(opened) => opened,
        Err(refused) => return local.tcp.close_with(&reply(refused.status)).await,
    };
    // 首次写入不会受阻；失败时由转发报告并取消隧道。
    let _ = local.tcp.write(reply(status::OK).to_vec().into(), Some(entry.common.stall)).await;
    log(format_args!("隧道 [SOCKS5] {} → {target}", local.peer));
    local.relay(entry, channel, &flow, Protocol::Socks5, &target).await;
}

async fn negotiate(local: &Local) -> Result<Target, Refusal> {
    let input = Patient { source: &local.tcp, idle: HANDSHAKE };
    let greeting = input.read_exact(2).await?;
    if greeting[1] == 0 {
        return Err(Fault::plain("客户端未提供任何认证方式").into());
    }
    if !input.read_exact(greeting[1].into()).await?.contains(&NO_AUTH) {
        return Err(Refusal::Method);
    }
    local.tcp.write(vec![VERSION, NO_AUTH].into(), Some(HANDSHAKE)).await?;
    let head = input.read_exact(4).await?;
    let [version, command, _, kind] = head[..] else { unreachable!("刚读取的 4 字节") };
    if version != VERSION {
        return Err(Fault::plain(format!("请求中的 SOCKS 版本不正确: 0x{version:x}")).into());
    }
    let Some(host) = read_host(&input, kind).await? else {
        let fault = Fault::plain(format!("不支持的地址类型 0x{kind:x}"));
        return Err(Refusal::Malformed(status::ADDRESS_TYPE_NOT_SUPPORTED, fault));
    };
    if host.is_empty() {
        return Err(Refusal::Malformed(status::HOST_UNREACHABLE, Fault::plain("请求中的域名为空")));
    }
    let port = read_port(&input).await?;
    if command == CONNECT { Ok(Target { host, port }) } else { Err(Refusal::Command(command)) }
}

async fn refuse(entry: &Entry, local: Local, refusal: Refusal) {
    let Local { tcp, peer, check } = local;
    let report = |code| reject(entry.metrics.as_ref(), check.as_ref(), Some(Protocol::Socks5), code);
    match refusal {
        Refusal::Method => {
            report("ERR_SOCKS_METHOD");
            log(format_args!("拒绝 [SOCKS5] {peer}: 客户端不支持\"无认证\"方式"));
            tcp.close_with(&NO_METHOD).await;
        }
        Refusal::Command(command) => {
            report("ERR_SOCKS_COMMAND");
            log(format_args!("拒绝 [SOCKS5] {peer}: 命令 0x{command:x} 不支持（仅支持 CONNECT）"));
            tcp.close_with(&reply(status::COMMAND_NOT_SUPPORTED)).await;
        }
        Refusal::Malformed(_, fault) if fault.is(TIMED_OUT) => {
            reject(entry.metrics.as_ref(), check.as_ref(), None, TIMED_OUT);
            log(format_args!("拒绝 {peer}: 握手超时（{}ms）", HANDSHAKE.as_millis()));
            tcp.reset();
        }
        // 应用已经复位，不是一条新的协议拒绝。
        Refusal::Malformed(_, fault) if !fault.code().is_empty() => tcp.reset(),
        Refusal::Malformed(code, fault) => {
            report("ERR_SOCKS_REQUEST");
            log(format_args!("拒绝 [SOCKS5] {peer}: {fault}"));
            tcp.close_with(&reply(code)).await;
        }
    }
}
