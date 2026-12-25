//! 固定 TCP 映射。没有代理握手，也不能等首字节：否则会与先发欢迎消息的服务相互等待。

use crate::{
    connection::Local,
    metrics::Protocol,
    open::{Entry, Opened, open},
};
use twinferry_base::{Target, log::log};

pub async fn serve(entry: &Entry, local: Local, target: &Target) {
    let origin = local.origin(Protocol::Tcp);
    let Ok(Opened { channel, flow }) = open(entry, origin, &target.clone().into(), local.gone()).await else {
        return local.tcp.reset();
    };
    log(format_args!("隧道 [TCP] {} → {target}", local.peer));
    local.relay(entry, channel, &flow, Protocol::Tcp, target).await;
}
