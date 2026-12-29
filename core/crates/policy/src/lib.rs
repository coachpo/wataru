//! 分流规则、离线规则库与 IP 路由投影。
//!
//! 只判定业务目标走哪条路，不拨号、不解析域名。固定映射、线路自身的拨号和引导解析不经过这里。

pub mod address;
mod archive;
pub mod database;
pub mod domains;
mod policy;
mod rule;
pub mod source;

pub use database::Database;
pub use policy::{Policy, PolicyProfile, Projection, Request};
pub use rule::{Action, Decision};
pub use source::{Fetch, Reply};
