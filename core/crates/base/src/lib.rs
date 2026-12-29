//! 内核各层共用的基础设施。不依赖隧道协议，不区分入口和出口，也不改变宿主进程的状态。

pub mod abort;
pub mod addr;
pub mod clock;
pub mod config;
pub mod dial;
pub mod events;
pub mod fault;
pub mod listener;
pub mod log;
pub mod resolve;
pub mod service;
pub mod sock;
pub mod tasks;

pub use abort::Abort;
pub use addr::Target;
pub use fault::{Fault, Result};
