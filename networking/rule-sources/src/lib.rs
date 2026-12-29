//! 规则的外部来源：用户订阅的下载，推荐规则的快照与更新。
//!
//! 每次操作都由控制台以独立的短命进程执行，请求经标准输入传入，结果是标准输出里的一个 JSON。
//! 订阅地址、查询参数和下载失败的细节不进入参数、环境、日志或标准错误。

pub mod recommended;
mod release;
pub mod subscription;
#[cfg(test)]
mod testing;
mod tunnel;
