//! macOS 控制台的后端：经标准输入输出接收请求，预检配置，启动、查询和停止后台实例。

mod adapter;
mod output;
mod preflight;

pub use adapter::main;
