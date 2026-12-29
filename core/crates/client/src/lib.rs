//! 本地入口：在一个监听上提供 SOCKS5、HTTP 和 CONNECT 代理，或固定 TCP 映射。
//!
//! [`Engine`] 管理监听、选路和全部会话，可以反复启动和停止，运行中更换配置不影响监听和已有连接。它不登记
//! 信号、不派生进程，也不结束宿主进程；需要宿主配合的事见 [`Host`]。

pub mod bridge;
pub mod checks;
pub mod connection;
mod engine;
pub mod fixed;
mod host;
pub mod http;
mod ip_routes;
pub mod metrics;
pub mod open;
pub mod probe;
pub mod socks5;

pub use engine::{Bridge, Check, Engine, Listening, Prepared, Settings, Snapshot};
pub use host::{Host, IpSession, Standalone};
