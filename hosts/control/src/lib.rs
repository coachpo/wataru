//! macOS 控制台的后端：经标准输入输出接收请求，预检配置，启动、切换、查询和停止后台实例。
//!
//! 一个进程只服务一个状态目录和一种角色：本地入口（[`client`]）或网络出口（[`exit`]）。

mod adapter;
mod client;
mod exit;
mod output;
mod preflight;

pub use adapter::main;
