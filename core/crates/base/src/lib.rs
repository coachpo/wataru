//! 内核各角色共用的基础设施。不依赖隧道协议，也不区分入口和出口。

pub mod abort;
pub mod addr;
pub mod cli;
pub mod clock;
pub mod config;
pub mod dial;
pub mod fault;
pub mod instance;
pub mod ipc;
pub mod listener;
pub mod log;
pub mod process;
pub mod profile;
pub mod resolve;
pub mod service;
pub mod sock;

pub use abort::Abort;
pub use addr::Target;
pub use fault::{Fault, Result};
