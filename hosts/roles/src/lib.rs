//! 入口和出口的角色外壳。
//!
//! 内核引擎不改变进程，这里负责其余部分：读取命令行、环境变量和文件，与监管者交换消息，登记信号，并在停机时
//! 结束进程。每个角色独占一个进程，由可执行文件在入口处选择。

pub mod cli;
pub mod client;
pub mod config;
pub mod identity;
pub mod server;
mod shell;
