//! 经公开接口验证选路。出口、站点和名称解析都在进程内，连接走真实回环。

mod business;
mod compatibility;
mod datagrams;
mod dns;
mod health;
mod lifecycle;
mod messages;
mod support;
