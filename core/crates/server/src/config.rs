//! 出口的参数。

use rustix::fs::{Access, access};
use std::{io, path::Path, time::Duration};
use wataru_base::{
    Fault, Result, Target,
    config::{Common, DEFAULT_MTU, Token, file_fault, valid_mtu},
};
use wataru_tls::ServerTls;
use wataru_tunnel::packet::{Capabilities, Grant};

const DNS_TTL: Duration = Duration::from_secs(60);

pub struct Config {
    pub common: Common,
    pub token: Token,
    pub tls: ServerTls,
    /// 只允许这一个 TCP 目标。不能与数据报同时启用。
    pub allow_target: Option<Target>,
    pub udp: bool,
    /// 提供 IP 会话的 Linux 组件，绝对路径。没有时不提供。
    pub tun_helper: Option<String>,
    /// IP 会话的 MTU 上限。
    pub mtu: u16,
    /// 目标名称的缓存时间，零表示不缓存。
    pub dns_ttl: Duration,
}

impl Config {
    /// 只转发 TCP、不限制目标的出口，监听回环上的动态端口。
    pub fn new(token: Token, tls: ServerTls) -> Self {
        Self {
            common: Common::default(),
            token,
            tls,
            allow_target: None,
            udp: false,
            tun_helper: None,
            mtu: DEFAULT_MTU,
            dns_ttl: DNS_TTL,
        }
    }

    /// 目标限制是授权边界，与它冲突的组合必须拒绝，不能悄悄忽略其中一项。
    pub fn check(&self) -> Result<()> {
        if self.allow_target.is_some() && (self.udp || self.tun_helper.is_some()) {
            return Err(Fault::new("ERR_CONFIG", "限定单个 TCP 目标时不能启用 UDP 或 IP 隧道"));
        }
        if !valid_mtu(self.mtu.into()) {
            return Err(Fault::new("ERR_CONFIG", "MTU 必须为 1280 至 9000"));
        }
        if let Some(helper) = &self.tun_helper {
            if !Path::new(helper).is_absolute() {
                return Err(Fault::new("ERR_CONFIG", "IP 隧道组件需要绝对路径"));
            }
            access(helper, Access::EXEC_OK).map_err(|error| file_fault(&io::Error::from(error), helper))?;
        }
        Ok(())
    }

    /// 数据报 RESULT 附带的能力。限定单一 TCP 目标时不允许 UDP 或 IP，[`Config::check`] 已拒绝这种组合。
    pub fn grant(&self) -> Grant {
        Grant { capabilities: Capabilities { udp: self.udp, ip: self.tun_helper.is_some() }, mtu: self.mtu }
    }
}
