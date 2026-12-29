//! Wataru 代理内核。
//!
//! 在自己的程序里运行本地代理入口（[`ClientEngine`]）或远端出口（[`ServerEngine`]）。两者互相独立，可以只
//! 启用 `client` 或 `server` 特性。
//!
//! ```no_run
//! use wataru_sdk::{Abort, ClientEngine, Configuration, Result, Selection, Settings, Standalone};
//!
//! # async fn run() -> Result<()> {
//! // 没有任何远端出口时，由本机直接访问目标。
//! let engine = ClientEngine::new(Standalone, Settings::new(Configuration::local()))?;
//! let listening = engine.start().await?;
//! println!("SOCKS5、HTTP 和 CONNECT 代理：{}", listening.address);
//!
//! // 配置了出口之后，运行中即可切换，监听地址和已有连接不变。
//! let exit = Selection { direct: false, endpoint_id: Some("tokyo".into()), ..Selection::default() };
//! engine.select(exit, &Abort::new()).await?;
//! engine.stop().await;
//! # Ok(())
//! # }
//! ```
//!
//! # 约定
//!
//! - 引擎运行在调用方的 tokio 运行时里，需要启用 I/O 和时间驱动。
//! - 引擎不登记信号、不派生进程、不改系统设置，也不结束宿主进程。停止之后监听、连接和任务都已释放。
//! - 传输组件（UU、cloudflared 等）由宿主管理：启动 [`Plan::routes`] 列出的线路，用
//!   [`ClientEngine::update`] 报告它们的本地端点，并在 [`Host::released`] 之后停止不再使用的。直接拨号的
//!   线路不需要宿主参与。
//! - 错误的 [`Fault::code`] 是稳定的契约，文字只供展示。缺少的配置一律报错，不会被当成允许直连。
//! - 内核的文字日志默认丢弃，需要时用 [`log::install`] 接收。

pub use wataru_base::{
    Abort, Fault, Result, Target,
    config::Token,
    events::{Event, Notice, Subscription},
    log,
    resolve::Resolver,
};
pub use wataru_tls::{ClientTls, ExitIdentity, ServerTls, Trust};
pub use wataru_tunnel::open::Identity;

#[cfg(feature = "client")]
pub use client::*;

#[cfg(feature = "client")]
mod client {
    pub use wataru_client::{
        Bridge, Check, Engine as ClientEngine, Host, IpSession, Listening, Prepared, Settings,
        Snapshot as ClientSnapshot, Standalone,
        metrics::{Connection, Protocol, Totals},
        probe,
    };
    pub use wataru_config::{
        Capture, CaptureMode, Change, Configuration, Endpoint, Inbound, Outlet, Plan, Remote, Route, RouteKind,
        RoutePolicy, RouteState, RouteStatus, Selection, Transport, Tunnel, UuStatus, UuTarget, Wanted,
    };
    pub use wataru_policy::{Action, Database, Decision, Policy, PolicyProfile, Request};
    pub use wataru_routing::{Health, LineID, LineReport, Preview, Purpose, preview};
}

/// 远端出口。类型名与入口重名的都放在这里。
#[cfg(feature = "server")]
pub mod server {
    pub use wataru_server::{Config, Connection, Kind, Listening, Server, Snapshot, Totals};
}

#[cfg(feature = "server")]
pub use wataru_server::Engine as ServerEngine;
