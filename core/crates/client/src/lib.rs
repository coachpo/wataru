//! 本地入口：HTTP、SOCKS5、固定 TCP 与系统扩展的本机桥。

pub mod bridge;
pub mod checks;
mod config;
pub mod connection;
pub mod desktop;
pub mod events;
pub mod fixed;
pub mod http;
mod ip_routes;
pub mod metrics;
pub mod open;
pub mod probe;
mod resolvers;
mod service;
pub mod socks5;

pub use config::{Config, HELP};
pub use service::main;
