//! 认识一个别处都没有的名称的出口。
//!
//! 运行产品出口的代码，只替换系统解析。本机解析不出这个名称，因此以它为目标的请求只要成功，就一定经过了
//! 这个出口；被问到过它的出口在当前目录留下 `resolved`。

use std::{fs, mem, net::SocketAddr, time::Duration};
use wataru_base::{
    config::Token,
    resolve::{Resolver, system_lookup},
};
use wataru_lab::{fixture, target::NAME};
use wataru_server::{Config, Engine, Server};
use wataru_tls::ServerTls;

/// 开始监听并返回端口，随进程结束。
pub async fn start(token_file: &str) -> u16 {
    let read = |name| fs::read(fixture::path(name)).expect("读取公开夹具");
    let tls = ServerTls::new(&read("tls-server.pem"), &read("tls-server-key.pem")).expect("夹具有效");
    let config = Config::new(Token::load(token_file).expect("凭据有效"), tls);
    let resolver = Resolver::with_lookup(Duration::ZERO, |host, configured| {
        if host != NAME {
            return system_lookup(host, configured);
        }
        fs::write("resolved", "").expect("记录解析");
        Ok(vec![SocketAddr::from(([127, 0, 0, 1], 0))])
    });
    let engine = Engine::with_server(Server::with_resolver(config, resolver));
    let port = engine.start().await.expect("监听出口").port();
    // 丢弃引擎会停止监听。
    mem::forget(engine);
    port
}
