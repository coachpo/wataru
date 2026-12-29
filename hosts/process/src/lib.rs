//! 宿主进程的公共设施：启动时的状态清理、停机信号、日志输出、单实例通道和父子通道。
//!
//! 这些都作用于整个进程，因此不属于内核。各角色由可执行文件在入口处选择。

pub mod files;
pub mod instance;
pub mod ipc;
pub mod log;
mod startup;

pub use startup::{Signals, enter, raise_file_limit, signal_name, startup};
