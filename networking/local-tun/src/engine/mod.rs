//! 选路引擎。
//!
//! 引擎在自己的线程上单线程运行：重编译规则不会卡住数据包，各请求之间的交错只发生在等待归属或解析时。

mod config;
mod decider;
mod files;
mod groups;
mod handle;
mod leases;
mod matcher;
mod names;
mod origin;
mod owner;
mod preview;
mod recommended;
mod resolver;
mod router;
mod rules;
pub mod subscriptions;
#[cfg(test)]
mod tests;

use futures::future::LocalBoxFuture;
use std::{
    fs::File,
    io::Read,
    net::IpAddr,
    rc::Rc,
    time::{SystemTime, UNIX_EPOCH},
};
use tokio::sync::OnceCell;
use wataru_base::clock::Tick;

pub use config::{Config, Listeners};
pub use decider::{Action, Report};
pub use handle::Engine;
pub use preview::main as preview;

/// 拒绝一条连接的原因。原样出现在事件与预览结果里，界面按它说明。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Refusal(pub &'static str);

pub type Decide<T> = std::result::Result<T, Refusal>;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Family {
    V4,
    V6,
}

impl Family {
    pub fn of(address: IpAddr) -> Self {
        if address.is_ipv4() { Self::V4 } else { Self::V6 }
    }
}

/// 连接的来源应用。查不到时各字段为空。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Owner {
    pub process: Option<String>,
    pub bundle: Option<String>,
    pub pid: Option<i64>,
    pub process_path: Option<String>,
    pub signing_id: Option<String>,
    pub parent_bundle: Option<String>,
    pub app_name: Option<String>,
    /// `socket` 表示由套接字确认，`forwarder` 是本机的转发组件，`unknown` 是不能确认。
    pub origin_status: Option<String>,
}

/// 判定时才去取得的外部事实。
pub trait Evidence {
    fn owner(&self) -> LocalBoxFuture<'_, Rc<Owner>>;
    /// 在物理网络上解析域名，返回首个可用地址。
    fn resolve<'a>(&'a self, host: &'a str, family: Family) -> LocalBoxFuture<'a, Decide<IpAddr>>;
}

/// 一条待判定的新连接。归属和解析只在规则真正需要时查询，结果在这次判定内共用。
pub struct Subject<'a> {
    /// 规范化的域名，或地址的规范文本。
    pub host: &'a str,
    /// `host` 是地址时的地址。
    pub address: Option<IpAddr>,
    /// 预览域名时没有地址族。
    pub family: Option<Family>,
    pub port: u16,
    pub source_port: Option<u16>,
    pub preview: bool,
    evidence: &'a dyn Evidence,
    owner: OnceCell<Rc<Owner>>,
    resolved: OnceCell<Decide<IpAddr>>,
}

impl<'a> Subject<'a> {
    pub fn new(
        host: &'a str,
        address: Option<IpAddr>,
        family: Option<Family>,
        port: u16,
        evidence: &'a dyn Evidence,
    ) -> Self {
        Self {
            host,
            address,
            family,
            port,
            source_port: None,
            preview: false,
            evidence,
            owner: OnceCell::new(),
            resolved: OnceCell::new(),
        }
    }

    pub async fn owner(&self) -> &Rc<Owner> {
        self.owner.get_or_init(|| self.evidence.owner()).await
    }

    /// 原始地址或本次判定中先前规则已查到的地址，不发起查询。
    fn known_address(&self) -> Decide<Option<IpAddr>> {
        Ok(self.address.or(self.resolved.get().copied().transpose()?))
    }

    /// 直连解析的结果。预览不解析。
    pub async fn resolve(&self) -> Decide<IpAddr> {
        if self.preview {
            return Err(Refusal("resolution_required"));
        }
        let family = self.family.ok_or(Refusal("dns_failed"))?;
        let lookup = || async {
            let address = self.evidence.resolve(self.host, family).await?;
            if Family::of(address) == family { Ok(address) } else { Err(Refusal("dns_failed")) }
        };
        *self.resolved.get_or_init(lookup).await
    }
}

/// 引擎使用的时钟，测试可以替换。单位都是毫秒。
#[derive(Clone)]
pub struct Clock {
    /// 单调时间。
    pub now: Rc<dyn Fn() -> f64>,
    /// 系统时间，与控制台写入的时间戳比较。
    pub wall: Rc<dyn Fn() -> i64>,
}

impl Clock {
    pub fn system() -> Self {
        let started = Tick::now();
        let wall = || SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis() as i64;
        Self { now: Rc::new(move || started.elapsed().as_secs_f64() * 1000.0), wall: Rc::new(wall) }
    }
}

/// 向给定的服务器解析一个域名在一个地址族里的全部地址。失败时没有结果。
pub type Resolve = Rc<dyn Fn(String, Family, Rc<[IpAddr]>) -> LocalBoxFuture<'static, Option<Vec<IpAddr>>>>;

/// 不能预测的字节。
fn random<const N: usize>() -> [u8; N] {
    let mut bytes = [0; N];
    File::open("/dev/urandom").and_then(|mut source| source.read_exact(&mut bytes)).expect("系统随机数可用");
    bytes
}
